//! GP tasks: Codex runs them and keeps their conversations; Agent Planet keeps what the windows
//! show, who owns each task and when it was used. The old app's codex-runner.js.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::input::{self, Image, Skill};
use crate::items;
use crate::models::{self, Model};
use crate::server::{AppServer, Handler, Options};
use crate::store::{self, Files, MODES, Meta};
use crate::usage::{self, Accumulator, Price, Score};

const NEW_TITLE: &str = "新しいタスク";
const CUT_OFF: &str =
    "Agent Planet が終了したため、作業が中断されました。履歴を確認してから再開してください。";
const SIGN_IN_FIRST: &str = "設定 → アカウントで Codex にサインインしてください。";

/// The old app's values.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);
pub const PUBLISH_DELAY: Duration = Duration::from_millis(60);
pub const SAVE_DELAY: Duration = Duration::from_millis(250);
const SAVE_RETRY_MAX: Duration = Duration::from_secs(5);

/// What the runner tells the windows. Delivered in the order things happened; the receiver
/// must not call back into the runner.
#[derive(Clone, Debug)]
pub enum Event {
    /// A task's summary changed.
    Task(Value),
    Turn {
        task_id: String,
        turn: Value,
    },
    Removed(String),
    Models(Vec<Model>),
    /// A task asks something.
    Approval {
        task_id: String,
    },
    /// A turn ended: `done`, `stopped` or `error`.
    Finished {
        task_id: String,
        status: &'static str,
    },
}

pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

/// See [`RunnerOptions::instructions`].
pub type Instructions = Arc<dyn Fn(&Meta) -> String + Send + Sync>;

pub struct RunnerOptions {
    pub data_home: PathBuf,
    pub attachments: PathBuf,
    /// The work server.
    pub server: Options,
    pub sink: Sink,
    /// The user's custom instructions for Codex, for one task: a team may keep them from
    /// its members. Called with no lock of the runner held.
    pub instructions: Instructions,
    pub price: Price,
    /// MCP servers whose tool calls need no approval: Agent Planet's own, whose use the user
    /// chose in the settings.
    pub trusted_mcp: Vec<String>,
    /// Developer instructions added to a task that mounts the named MCP server.
    pub mcp_guidance: Vec<(String, String)>,
    pub stop_timeout: Duration,
}

/// A task to create.
#[derive(Clone, Debug, Default)]
pub struct NewTask {
    pub workspace: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    pub instructions: String,
    pub mcp_servers: Map<String, Value>,
    /// Nobody watches the task: it never asks, and what its mode does not allow is refused.
    pub unattended: bool,
    /// Marks a bridged subagent's task, which task lists leave out (`Meta::subagent`).
    pub subagent: Option<Value>,
    /// `{id, childId}` or `{id, role: "leader"}` of a task a team owns (`Meta::team`).
    pub team: Option<Value>,
}

/// A copy of a task's conversation, made for a side chat beside it.
#[derive(Clone, Debug)]
pub struct Forked {
    /// The new task's summary.
    pub task: Value,
    /// It holds the task's conversation. Not when there was nothing to copy yet.
    pub copied: bool,
    /// The task was working when it was copied.
    pub running: bool,
}

/// What `update` changes; `None` leaves a field as it is.
#[derive(Clone, Debug, Default)]
pub struct Patch {
    pub title: Option<String>,
    pub archived: Option<bool>,
    pub pinned: Option<bool>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    pub instructions: Option<String>,
    pub mcp_servers: Option<Map<String, Value>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Done,
    Stopped,
    Error,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Done => "done",
            Status::Stopped => "stopped",
            Status::Error => "error",
        }
    }
}

/// A turn's start as `send` waits for it: Codex's turn ID, or why there is none.
type Ready = watch::Receiver<Option<Result<String, String>>>;

struct Live {
    /// Tells this run from a later one of the same task.
    run: u64,
    /// Our ID of the turn.
    turn_key: String,
    codex_turn: Option<String>,
    /// `turn/start` was answered.
    acknowledged: bool,
    /// A `turn/completed` that arrived before that answer.
    early_completion: Option<Value>,
    ended: bool,
    stopping: bool,
    ready: watch::Sender<Option<Result<String, String>>>,
    done: CancellationToken,
    accounting: Accumulator,
    baseline_known: bool,
    /// The last trusted `tokenUsage`.
    usage: Option<Value>,
    context: String,
    /// Why the turn was stopped by Agent Planet.
    refusal: Option<String>,
    publish_scheduled: bool,
}

struct Entry {
    meta: Meta,
    /// Loaded while a turn runs or changes are not saved yet.
    turns: Option<Vec<Value>>,
    dirty: bool,
    /// Bumped by every change, to tell whether a write caught up.
    version: u64,
    save_scheduled: bool,
    /// The MCP servers changed: the next turn unloads the conversation before resuming it,
    /// which reads them again.
    reload: bool,
}

impl Entry {
    fn changed(&mut self) {
        self.dirty = true;
        self.version += 1;
    }

    /// The turn that is running (the last one).
    fn live_turn(&mut self) -> Option<&mut Value> {
        self.turns.as_mut().and_then(|turns| turns.last_mut())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    UserInput,
    Command,
    File,
}

struct Permission {
    /// The request ID as the windows name it.
    key: String,
    /// The request ID as Codex sent it.
    raw: Value,
    task: String,
    kind: Kind,
    /// `CodexPermission` in web/src/types.ts.
    view: Value,
}

impl Permission {
    /// The answer that lets Codex go on without one from the user.
    fn dismissal(&self) -> Value {
        match self.kind {
            Kind::UserInput => json!({ "answers": {} }),
            _ => json!({ "decision": "cancel" }),
        }
    }
}

#[derive(Default)]
struct State {
    /// Task IDs in the order of creation.
    order: Vec<String>,
    entries: HashMap<String, Entry>,
    live: HashMap<String, Live>,
    /// Tasks whose settings are changing (or which are being deleted).
    configuring: HashSet<String>,
    /// Codex thread ID to task ID.
    sessions: HashMap<String, String>,
    permissions: Vec<Permission>,
    models: Vec<Model>,
    model_account: Option<String>,
    model_generation: u64,
    next_run: u64,
    closing: bool,
}

impl State {
    fn summary(&self, id: &str) -> Option<Value> {
        let entry = self.entries.get(id)?;
        Some(entry.meta.summary(
            self.live.contains_key(id),
            self.permissions.iter().any(|p| p.task == id),
        ))
    }

    fn task_event(&self, id: &str, events: &mut Vec<Event>) {
        if let Some(summary) = self.summary(id) {
            events.push(Event::Task(summary));
        }
    }

    fn turn_event(&self, id: &str, events: &mut Vec<Event>) {
        if let Some(turn) = self
            .entries
            .get(id)
            .and_then(|entry| entry.turns.as_ref())
            .and_then(|turns| turns.last())
        {
            events.push(Event::Turn {
                task_id: id.to_string(),
                turn: turn.clone(),
            });
        }
    }

    fn live_run(&mut self, id: &str, run: u64) -> Option<&mut Live> {
        self.live.get_mut(id).filter(|live| live.run == run)
    }

    fn invalidate_models(&mut self, events: &mut Vec<Event>) {
        self.model_generation += 1;
        self.models.clear();
        self.model_account = None;
        events.push(Event::Models(Vec::new()));
    }
}

struct ModelList {
    models: Vec<Model>,
    account_key: Option<String>,
}

struct Choice {
    model: String,
    effort: String,
    account_key: Option<String>,
    fast: bool,
}

/// Where a run stands, between the steps of starting its turn.
enum Phase {
    Ended,
    Stopping,
    Going,
}

/// A new turn for a task whose turn is still running. Callers that retry match this type;
/// its text is only what the user reads.
#[derive(Debug)]
pub struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("作業中です。追加指示として送ってください")
    }
}

impl std::error::Error for Busy {}

pub struct Runner {
    pub server: Arc<AppServer>,
    files: Files,
    attachments: PathBuf,
    state: Mutex<State>,
    /// Orders the writes of the data folder. Taken before `publishing` and `state`.
    writing: Mutex<()>,
    /// Orders the events. Taken before `state`.
    publishing: Mutex<()>,
    sink: Sink,
    instructions: Instructions,
    price: Price,
    trusted_mcp: Vec<String>,
    mcp_guidance: Vec<(String, String)>,
    stop_timeout: Duration,
    this: Weak<Runner>,
}

struct WorkSide(Weak<Runner>);

impl Handler for WorkSide {
    fn notification(&self, method: &str, params: &Value) {
        if let Some(runner) = self.0.upgrade() {
            runner.notification(method, params);
        }
    }

    fn request(&self, server: &AppServer, id: Value, method: &str, params: Value) {
        if let Some(runner) = self.0.upgrade() {
            runner.client_request(server, id, method, &params);
        }
    }

    fn stopped(&self, error: &str, idle: bool) {
        if let Some(runner) = self.0.upgrade() {
            runner.server_stopped(error, idle);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn clip(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// A request ID as the windows send it back.
fn request_key(id: &Value) -> String {
    match id {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// `sandboxPolicy` of a turn.
pub fn sandbox_policy(mode: &str, workspace: &str) -> Value {
    match mode {
        "read-only" => json!({ "type": "readOnly", "networkAccess": true }),
        "danger-full-access" => json!({ "type": "dangerFullAccess" }),
        _ => json!({
            "type": "workspaceWrite", "writableRoots": [workspace], "networkAccess": true,
            "excludeTmpdirEnvVar": true, "excludeSlashTmp": true,
        }),
    }
}

fn approval_policy(meta: &Meta) -> &'static str {
    let never = meta.permission_mode == "read-only"
        || meta.permission_policy == "deny"
        || meta.permission_mode == "danger-full-access";
    if never { "never" } else { "on-request" }
}

fn new_turn(key: &str, text: &str, images: &[Image]) -> Value {
    json!({
        "id": key, "startedAt": now(), "endedAt": null, "status": "running",
        "stopReason": null, "error": null,
        "user": { "text": text, "images": images }, "items": [],
    })
}

/// Marks what the old app left behind: turns it estimated before it counted responses, and a
/// turn that was running when it ended. Whether anything changed.
fn recover(meta: &mut Meta, turns: &mut [Value]) -> bool {
    let mut changed = false;
    let mut legacy = false;
    for turn in turns.iter_mut() {
        if legacy && turn["previousLegacyEstimate"] != true {
            turn["previousLegacyEstimate"] = true.into();
            changed = true;
        }
        if usage::is_legacy(&turn["usage"]) {
            legacy = true;
        }
        if turn["status"] != "running" {
            continue;
        }
        // A saved request that never ended does not show whether Codex took it: never sent
        // again.
        changed = true;
        turn["status"] = "cancelled".into();
        if let Some(turn) = turn.as_object_mut() {
            turn.remove("outputSpeed");
        }
        turn["endedAt"] = now().into();
        turn["error"] = json!({ "message": CUT_OFF });
        let total = meta.score.unwrap_or_default().plus(Score::UNKNOWN);
        turn["totalScore"] = json!(total);
        meta.score = Some(total);
        meta.status = "stopped".into();
    }
    changed
}

impl Runner {
    /// Loads the saved tasks. Starts no process.
    pub fn open(options: RunnerOptions) -> anyhow::Result<Arc<Self>> {
        let files = Files::new(&options.data_home);
        let mut state = State::default();
        for id in files.load_index()? {
            let Some((mut meta, mut turns)) = files.load_record(&id)? else {
                continue;
            };
            if recover(&mut meta, &mut turns) {
                files.save_record(&id, &store::encode(&meta, &turns)?)?;
            }
            if let Some(session) = &meta.session_id {
                state.sessions.insert(session.clone(), id.clone());
            }
            state.order.push(id.clone());
            state.entries.insert(
                id,
                Entry {
                    meta,
                    turns: None,
                    dirty: false,
                    version: 0,
                    save_scheduled: false,
                    reload: false,
                },
            );
        }
        Ok(Arc::new_cyclic(|this| Runner {
            server: AppServer::new(options.server, Arc::new(WorkSide(this.clone()))),
            files,
            attachments: options.attachments,
            state: Mutex::new(state),
            writing: Mutex::new(()),
            publishing: Mutex::new(()),
            sink: options.sink,
            instructions: options.instructions,
            price: options.price,
            trusted_mcp: options.trusted_mcp,
            mcp_guidance: options.mcp_guidance,
            stop_timeout: options.stop_timeout,
            this: this.clone(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn arc(&self) -> Arc<Self> {
        self.this
            .upgrade()
            .expect("the runner is alive while it runs")
    }

    /// Changes the state and sends what that produced, in order.
    fn publish<T>(&self, change: impl FnOnce(&mut State, &mut Vec<Event>) -> T) -> T {
        let _order = lock(&self.publishing);
        let mut events = Vec::new();
        let result = change(&mut self.state(), &mut events);
        for event in events {
            (self.sink)(event);
        }
        result
    }

    // ------------------------------------------------------------- reading

    pub fn meta(&self, id: &str) -> Option<Meta> {
        self.state().entries.get(id).map(|entry| entry.meta.clone())
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.state().summary(id)
    }

    /// Every task's summary, the latest used first.
    pub fn list(&self) -> Vec<(Meta, Value)> {
        let state = self.state();
        let mut tasks: Vec<(Meta, Value)> = state
            .order
            .iter()
            .filter_map(|id| Some((state.entries.get(id)?.meta.clone(), state.summary(id)?)))
            .collect();
        tasks.sort_by_key(|(meta, _)| std::cmp::Reverse(meta.updated_at));
        tasks
    }

    pub fn running(&self, id: &str) -> bool {
        self.state().live.contains_key(id)
    }

    /// Whether any turn is running.
    pub fn busy(&self) -> bool {
        !self.state().live.is_empty()
    }

    /// Damaged files set aside, which the user should hear of.
    pub fn damaged(&self) -> Vec<String> {
        self.files.damaged()
    }

    pub fn cached_models(&self) -> Vec<Model> {
        self.state().models.clone()
    }

    /// A task's turns, from memory or from disk.
    pub fn turns(&self, id: &str) -> anyhow::Result<Vec<Value>> {
        let _writing = lock(&self.writing);
        match self.state().entries.get(id) {
            None => bail!("Codex タスクが見つかりません"),
            Some(Entry {
                turns: Some(turns), ..
            }) => return Ok(turns.clone()),
            Some(_) => {}
        }
        self.files.load_turns(id)
    }

    pub fn pending_permissions(&self, id: &str) -> Vec<Value> {
        self.state()
            .permissions
            .iter()
            .filter(|permission| permission.task == id)
            .map(|permission| permission.view.clone())
            .collect()
    }

    // ------------------------------------------------------------- saving

    /// Writes a task's unsaved changes. The turns of a task that is not running are dropped
    /// from memory once they are on disk.
    fn write_now(&self, id: &str) -> anyhow::Result<()> {
        let _writing = lock(&self.writing);
        let loaded = match self.state().entries.get(id) {
            None => return Ok(()),
            Some(entry) if !entry.dirty => return Ok(()),
            Some(entry) => entry.turns.is_some(),
        };
        // Only the task changed: its turns are the ones on disk.
        let from_disk = if loaded {
            None
        } else {
            Some(self.files.load_turns(id)?)
        };
        let (bytes, version) = {
            let state = self.state();
            let Some(entry) = state.entries.get(id) else {
                return Ok(());
            };
            let turns = entry
                .turns
                .as_ref()
                .or(from_disk.as_ref())
                .context("the turns were not loaded")?;
            (store::encode(&entry.meta, turns)?, entry.version)
        };
        self.files.save_record(id, &bytes)?;
        let mut state = self.state();
        let running = state.live.contains_key(id);
        if let Some(entry) = state.entries.get_mut(id)
            && entry.version == version
        {
            entry.dirty = false;
            if !running {
                entry.turns = None;
            }
        }
        Ok(())
    }

    async fn save(&self, id: &str) -> anyhow::Result<()> {
        let runner = self.arc();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || runner.write_now(&id))
            .await?
            .context("Codex タスクを保存できませんでした")
    }

    /// Saves soon: a running turn changes many times a second.
    fn schedule_save(&self, id: &str, delay: Duration) {
        {
            let mut state = self.state();
            match state.entries.get_mut(id) {
                Some(entry) if !entry.save_scheduled => entry.save_scheduled = true,
                _ => return,
            }
        }
        let (runner, id) = (self.arc(), id.to_string());
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if let Some(entry) = runner.state().entries.get_mut(&id) {
                entry.save_scheduled = false;
            }
            if let Err(error) = runner.save(&id).await {
                tracing::warn!("Codex task: {error:#}");
                // Kept in memory and tried again.
                runner.schedule_save(&id, (delay * 2).min(SAVE_RETRY_MAX));
            }
        });
    }

    async fn save_index(&self) -> anyhow::Result<()> {
        let runner = self.arc();
        tokio::task::spawn_blocking(move || {
            let _writing = lock(&runner.writing);
            let ids = runner.state().order.clone();
            runner.files.save_index(&ids)
        })
        .await?
    }

    /// Sends the running turn to the windows soon, once for many small changes.
    fn schedule_publish(&self, id: &str, live: &mut Live) {
        if live.publish_scheduled {
            return;
        }
        live.publish_scheduled = true;
        let (runner, id, run) = (self.arc(), id.to_string(), live.run);
        tokio::spawn(async move {
            tokio::time::sleep(PUBLISH_DELAY).await;
            runner.publish(|state, events| {
                let due = state
                    .live_run(&id, run)
                    .is_some_and(|live| std::mem::take(&mut live.publish_scheduled) && !live.ended);
                if due {
                    state.turn_event(&id, events);
                }
            });
        });
    }

    // ------------------------------------------------------------- models

    async fn read_models(&self, refresh: bool) -> anyhow::Result<ModelList> {
        let _lease = self.server.lease().await?;
        let reply = self
            .server
            .request("account/read", json!({ "refreshToken": false }))
            .await?;
        let account = &reply["account"];
        if account["type"] != "chatgpt" {
            self.invalidate_models();
            return Ok(ModelList {
                models: Vec::new(),
                account_key: None,
            });
        }
        let account_key = models::account_key(account);
        let generation = {
            let mut state = self.state();
            if account_key.is_some()
                && !state.models.is_empty()
                && !refresh
                && state.model_account == account_key
            {
                return Ok(ModelList {
                    models: state.models.clone(),
                    account_key,
                });
            }
            if state.model_account != account_key {
                state.models.clear();
            }
            state.model_generation
        };
        let models = models::read_all(&self.server).await?;
        self.publish(|state, events| {
            if state.model_generation != generation {
                bail!("Codex の接続状態が変わりました。再度モデルを取得してください。");
            }
            state.model_account = account_key.clone();
            state.models = models.clone();
            events.push(Event::Models(models.clone()));
            Ok(())
        })?;
        Ok(ModelList {
            models,
            account_key,
        })
    }

    /// The account's models; empty when not signed in.
    pub async fn models(&self, refresh: bool) -> anyhow::Result<Vec<Model>> {
        Ok(self.read_models(refresh).await?.models)
    }

    /// Forgets the models: the account may have changed.
    pub fn invalidate_models(&self) {
        self.publish(|state, events| state.invalidate_models(events));
    }

    /// The model and level to use, never another one than asked for.
    async fn selection(&self, model: Option<&str>, effort: Option<&str>) -> anyhow::Result<Choice> {
        let list = self.read_models(false).await?;
        if list.models.is_empty() {
            bail!(SIGN_IN_FIRST);
        }
        let selected = match model.filter(|model| !model.is_empty()) {
            Some(wanted) => list.models.iter().find(|model| model.id == wanted),
            None => list
                .models
                .iter()
                .find(|model| model.is_default)
                .or_else(|| list.models.first()),
        };
        let selected = selected
            .context("選択した Codex モデルは利用できません。モデルを選び直してください。")?;
        let effort = effort
            .filter(|effort| !effort.is_empty())
            .unwrap_or(&selected.default_effort);
        if !selected.efforts.iter().any(|known| known == effort) {
            bail!("この Codex モデルは指定した推論レベルに対応していません");
        }
        Ok(Choice {
            model: selected.id.clone(),
            effort: effort.to_string(),
            account_key: list.account_key.clone(),
            fast: selected.fast.is_some(),
        })
    }

    /// The skills Codex offers in a folder.
    pub async fn skills(&self, workspace: &str) -> anyhow::Result<Vec<Skill>> {
        let _lease = self.server.lease().await?;
        input::list_skills(&self.server, workspace).await
    }

    // ------------------------------------------------------------- tasks

    pub async fn create(&self, new: NewTask) -> anyhow::Result<Value> {
        if self.state().closing {
            bail!("アプリを終了しています");
        }
        if new.workspace.trim().is_empty() || !std::path::Path::new(&new.workspace).is_dir() {
            bail!("ワークスペースのフォルダが不正です");
        }
        let mode = new
            .permission_mode
            .unwrap_or_else(|| "workspace-write".into());
        if !MODES.contains(&mode.as_str()) {
            bail!("権限モードが不正です");
        }
        let choice = self
            .selection(new.model.as_deref(), new.effort.as_deref())
            .await?;
        let id = Uuid::new_v4().to_string();
        let created = now();
        let workspace = std::path::absolute(&new.workspace)?
            .to_string_lossy()
            .into_owned();
        let meta = Meta {
            id: id.clone(),
            title: NEW_TITLE.into(),
            workspace,
            model: Some(choice.model),
            effort: Some(choice.effort),
            account_key: choice.account_key,
            permission_mode: mode,
            instructions: new.instructions,
            mcp_servers: new.mcp_servers,
            permission_policy: if new.unattended { "deny" } else { "ask" }.into(),
            session_id: None,
            status: "idle".into(),
            created_at: created,
            updated_at: created,
            archived: false,
            pinned: false,
            score: Some(Score::default()),
            token_total: Value::Null,
            usage: None,
            team: new.team,
            subagent: new.subagent,
            side_chat: None,
            ab: None,
            extra: Map::new(),
        };
        self.add_task(meta, false).await
    }

    /// Stores a new task and announces it; nothing stays of one that cannot be stored.
    /// `reload`: see `Entry::reload`.
    async fn add_task(&self, meta: Meta, reload: bool) -> anyhow::Result<Value> {
        let id = meta.id.clone();
        {
            let mut state = self.state();
            if let Some(session) = &meta.session_id {
                state.sessions.insert(session.clone(), id.clone());
            }
            state.order.push(id.clone());
            state.entries.insert(
                id.clone(),
                Entry {
                    meta,
                    turns: Some(Vec::new()),
                    dirty: true,
                    version: 1,
                    save_scheduled: false,
                    reload,
                },
            );
        }
        let saved = match self.save(&id).await {
            Ok(()) => self.save_index().await,
            Err(error) => Err(error),
        };
        if let Err(error) = saved {
            {
                let mut state = self.state();
                state.entries.remove(&id);
                state.sessions.retain(|_, task| *task != id);
                state.order.retain(|other| *other != id);
            }
            let _ = self.save_index().await;
            let _ = self.files.delete_record(&id);
            return Err(error);
        }
        self.publish(|state, events| {
            state.task_event(&id, events);
            state.summary(&id)
        })
        .context("Codex タスクが見つかりません")
    }

    /// A read-only task that starts from a copy of `source`'s conversation, for a side chat
    /// beside it. It never asks, and mounts no MCP server. A working task is copied up to its
    /// last finished turn, since Codex cannot copy one in progress. It runs on `picked`, a
    /// model and a level (`None`: the model's usual one), or without one on the source's.
    pub async fn fork(
        &self,
        source: &str,
        side_chat: Value,
        picked: Option<(&str, Option<&str>)>,
    ) -> anyhow::Result<Forked> {
        if self.state().closing {
            bail!("アプリを終了しています");
        }
        let from = self.meta(source).context("Codex タスクが見つかりません")?;
        let (model, effort) = match picked {
            Some((model, effort)) => (Some(model), effort),
            None => (from.model.as_deref(), from.effort.as_deref()),
        };
        let choice = self.selection(model, effort).await?;
        // The rule of a turn (`execute`): a conversation never moves to another account.
        if from.session_id.is_some()
            && (from.account_key.is_none() || choice.account_key != from.account_key)
        {
            bail!("Codex のサインイン先が変わったため、このタスクの会話を写せません");
        }
        let running = self.running(source);
        let session_id = match &from.session_id {
            Some(thread) => {
                self.copy_conversation(thread, running, &from.workspace, &choice)
                    .await?
            }
            None => None,
        };
        let copied = session_id.is_some();
        let created = now();
        let meta = Meta {
            id: Uuid::new_v4().to_string(),
            title: "サイドチャット".into(),
            workspace: from.workspace,
            model: Some(choice.model),
            effort: Some(choice.effort),
            account_key: choice.account_key,
            permission_mode: "read-only".into(),
            instructions: String::new(),
            mcp_servers: Map::new(),
            permission_policy: "deny".into(),
            session_id,
            status: "idle".into(),
            created_at: created,
            updated_at: created,
            archived: false,
            pinned: false,
            score: Some(Score::default()),
            token_total: Value::Null,
            usage: None,
            team: None,
            subagent: None,
            side_chat: Some(side_chat),
            ab: None,
            extra: Map::new(),
        };
        // The copy is loaded with the fork's few settings, and a loaded conversation ignores
        // the ones a resume passes: the first turn unloads it, so that it runs with the
        // settings of every other conversation (`thread_params`).
        let task = self.add_task(meta, copied).await?;
        Ok(Forked {
            task,
            copied,
            running,
        })
    }

    /// Codex's copy of a conversation; `None` when it has no finished turn to copy yet.
    async fn copy_conversation(
        &self,
        thread: &str,
        running: bool,
        workspace: &str,
        choice: &Choice,
    ) -> anyhow::Result<Option<String>> {
        let _lease = self.server.lease().await?;
        let mut params = json!({
            "threadId": thread, "model": choice.model, "cwd": workspace,
            "sandbox": "read-only", "approvalPolicy": "never", "ephemeral": false,
            "excludeTurns": true, "config": { "model_reasoning_effort": choice.effort },
        });
        if running {
            let listed = self
                .server
                .request(
                    "thread/turns/list",
                    json!({ "threadId": thread, "limit": 20, "sortDirection": "desc" }),
                )
                .await?;
            let finished = listed["data"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|turn| turn["status"] != "inProgress")
                .and_then(|turn| turn["id"].as_str());
            let Some(last) = finished else {
                return Ok(None);
            };
            params["lastTurnId"] = last.into();
        }
        let result = self.server.request("thread/fork", params).await?;
        let copy = result["thread"]["id"]
            .as_str()
            .filter(|copy| !copy.is_empty() && *copy != thread)
            .context("Codex の会話を写せませんでした")?;
        Ok(Some(copy.to_string()))
    }

    pub async fn update(&self, id: &str, patch: Patch) -> anyhow::Result<Value> {
        let model_change = patch.model.is_some() || patch.effort.is_some();
        let config_change = model_change
            || patch.permission_mode.is_some()
            || patch.instructions.is_some()
            || patch.mcp_servers.is_some();
        let _configuring = {
            let mut state = self.state();
            if !state.entries.contains_key(id) {
                bail!("Codex タスクが見つかりません");
            }
            if config_change {
                if state.live.contains_key(id) || state.configuring.contains(id) {
                    bail!("作業が終わってから設定を変更してください");
                }
                state.configuring.insert(id.to_string());
            }
            config_change.then(|| Configuring {
                runner: self,
                id: id.to_string(),
            })
        };
        if patch
            .permission_mode
            .as_ref()
            .is_some_and(|mode| !MODES.contains(&mode.as_str()))
        {
            bail!("権限モードが不正です");
        }
        let choice = if model_change {
            let meta = self.meta(id).context("Codex タスクが見つかりません")?;
            let choice = self
                .selection(
                    patch.model.as_deref().or(meta.model.as_deref()),
                    patch.effort.as_deref().or(meta.effort.as_deref()),
                )
                .await?;
            if meta.session_id.is_some()
                && (meta.account_key.is_none() || choice.account_key != meta.account_key)
            {
                bail!(
                    "Codex のサインイン先が変わったか照合できません。新しいタスクを作成してください。"
                );
            }
            Some(choice)
        } else {
            None
        };
        let title = match patch.title.as_deref().map(str::trim) {
            Some("") => bail!("タイトルが空です"),
            Some(title) => Some(clip(title, 200)),
            None => None,
        };
        // Only the fields that change: a running turn keeps writing the others.
        let before = {
            let mut state = self.state();
            let entry = state
                .entries
                .get_mut(id)
                .context("Codex タスクが見つかりません")?;
            let before = entry.meta.clone();
            let meta = &mut entry.meta;
            if let Some(mode) = &patch.permission_mode {
                meta.permission_mode = mode.clone();
            }
            if let Some(choice) = &choice {
                meta.model = Some(choice.model.clone());
                meta.effort = Some(choice.effort.clone());
                meta.account_key = choice.account_key.clone();
            }
            if let Some(title) = &title {
                meta.title = title.clone();
            }
            if let Some(archived) = patch.archived {
                meta.archived = archived;
            }
            if let Some(pinned) = patch.pinned {
                meta.pinned = pinned;
            }
            if let Some(instructions) = &patch.instructions {
                meta.instructions = instructions.clone();
            }
            if let Some(servers) = &patch.mcp_servers {
                entry.reload |= meta.mcp_servers != *servers;
                meta.mcp_servers = servers.clone();
            }
            meta.updated_at = now();
            entry.changed();
            before
        };
        if let Err(error) = self.save(id).await {
            // A change that could not be stored is not kept in memory either.
            if let Some(entry) = self.state().entries.get_mut(id) {
                let meta = &mut entry.meta;
                if patch.permission_mode.is_some() {
                    meta.permission_mode = before.permission_mode;
                }
                if choice.is_some() {
                    meta.model = before.model;
                    meta.effort = before.effort;
                    meta.account_key = before.account_key;
                }
                if title.is_some() {
                    meta.title = before.title;
                }
                if patch.archived.is_some() {
                    meta.archived = before.archived;
                }
                if patch.pinned.is_some() {
                    meta.pinned = before.pinned;
                }
                if patch.instructions.is_some() {
                    meta.instructions = before.instructions;
                }
                if patch.mcp_servers.is_some() {
                    meta.mcp_servers = before.mcp_servers;
                }
                meta.updated_at = before.updated_at;
                entry.changed();
            }
            return Err(error);
        }
        self.publish(|state, events| {
            state.task_event(id, events);
            state.summary(id)
        })
        .context("Codex タスクが見つかりません")
    }

    /// Deletes a task and its history. Codex's own conversation stays: deleting a task must
    /// not prune the shared runtime and account state.
    pub async fn remove(&self, id: &str) -> anyhow::Result<()> {
        if self.meta(id).is_none() {
            bail!("Codex タスクが見つかりません");
        }
        self.stop(id).await?;
        let _configuring = {
            let mut state = self.state();
            if state.live.contains_key(id) || !state.configuring.insert(id.to_string()) {
                bail!("作業が終わってから削除してください");
            }
            Configuring {
                runner: self,
                id: id.to_string(),
            }
        };
        let at = {
            let mut state = self.state();
            let at = state.order.iter().position(|other| other == id);
            state.order.retain(|other| other != id);
            at
        };
        if let Err(error) = self.save_index().await {
            let mut state = self.state();
            let at = at.unwrap_or(state.order.len()).min(state.order.len());
            state.order.insert(at, id.to_string());
            return Err(error);
        }
        {
            let _writing = lock(&self.writing);
            let session = self
                .state()
                .entries
                .remove(id)
                .and_then(|entry| entry.meta.session_id);
            if let Some(session) = session {
                self.state().sessions.remove(&session);
            }
            // The windows say that the history is deleted (the old app left the file behind).
            if let Err(error) = self.files.delete_record(id) {
                tracing::warn!("cannot delete a Codex task's file: {error}");
            }
        }
        self.publish(|_, events| events.push(Event::Removed(id.to_string())));
        Ok(())
    }

    // ------------------------------------------------------------- turns

    /// Starts a turn. `context` is sent before `text` but is not shown as the user's message.
    pub fn run(
        &self,
        id: &str,
        text: &str,
        images: Vec<Image>,
        context: &str,
    ) -> anyhow::Result<Value> {
        self.start_run(id, text, images, context)
            .map(|(summary, _)| summary)
    }

    /// Like `run`, and returns once Codex has taken the turn.
    pub async fn run_to_start(
        &self,
        id: &str,
        text: &str,
        images: Vec<Image>,
        context: &str,
    ) -> anyhow::Result<()> {
        let (_, ready) = self.start_run(id, text, images, context)?;
        wait_ready(ready)
            .await
            .map(|_| ())
            .map_err(|error| anyhow!(error))
    }

    fn start_run(
        &self,
        id: &str,
        text: &str,
        images: Vec<Image>,
        context: &str,
    ) -> anyhow::Result<(Value, Ready)> {
        let (summary, run, ready) = {
            let _writing = lock(&self.writing);
            let loaded = match self.state().entries.get(id) {
                None => bail!("Codex タスクが見つかりません"),
                Some(entry) => entry.turns.is_some(),
            };
            let from_disk = if loaded {
                None
            } else {
                Some(self.files.load_turns(id)?)
            };
            self.publish(|state, events| {
                if state.closing {
                    bail!("アプリを終了しています");
                }
                if state.live.contains_key(id) {
                    return Err(Busy.into());
                }
                if state.configuring.contains(id) {
                    bail!("設定の変更が終わってから送信してください");
                }
                if text.trim().is_empty() && images.is_empty() {
                    bail!("メッセージが空です");
                }
                state.next_run += 1;
                let run = state.next_run;
                let entry = state
                    .entries
                    .get_mut(id)
                    .context("Codex タスクが見つかりません")?;
                if entry.turns.is_none() {
                    entry.turns = from_disk;
                }
                let turns = entry.turns.get_or_insert_default();
                let key = Uuid::new_v4().to_string();
                let baseline_known = turns.is_empty() || !entry.meta.token_total.is_null();
                let accounting = Accumulator::new(&entry.meta.token_total, baseline_known);
                turns.push(new_turn(&key, text, &images));
                entry.meta.updated_at = now();
                entry.meta.status = "running".into();
                if entry.meta.title == NEW_TITLE {
                    let line = text.trim().split('\n').next().unwrap_or("").trim_end();
                    let line = if line.is_empty() {
                        "画像付きタスク"
                    } else {
                        line
                    };
                    entry.meta.title = clip(line, 120);
                }
                entry.changed();
                let (ready, receiver) = watch::channel(None);
                state.live.insert(
                    id.to_string(),
                    Live {
                        run,
                        turn_key: key,
                        codex_turn: None,
                        acknowledged: false,
                        early_completion: None,
                        ended: false,
                        stopping: false,
                        ready,
                        done: CancellationToken::new(),
                        accounting,
                        baseline_known,
                        usage: None,
                        context: context.to_string(),
                        refusal: None,
                        publish_scheduled: false,
                    },
                );
                state.task_event(id, events);
                state.turn_event(id, events);
                let summary = state.summary(id).context("Codex タスクが見つかりません")?;
                Ok((summary, run, receiver))
            })?
        };
        let (runner, task) = (self.arc(), id.to_string());
        tokio::spawn(async move {
            if let Err(error) = runner.execute(&task, run).await {
                let stopping = runner
                    .state()
                    .live_run(&task, run)
                    .is_some_and(|live| live.stopping);
                let status = if stopping {
                    Status::Stopped
                } else {
                    Status::Error
                };
                runner.finish(&task, run, status, Some(format!("{error:#}")));
            }
        });
        Ok((summary, ready))
    }

    /// Sends a message: a new turn, or more instructions for the running one. Returns once
    /// Codex has taken it.
    pub async fn send(&self, id: &str, text: &str, images: Vec<Image>) -> anyhow::Result<()> {
        if text.trim().is_empty() && images.is_empty() {
            bail!("メッセージが空か形式が不正です");
        }
        if self.running(id) {
            if !self.steer(id, text, images).await? {
                bail!("追加指示を送信できませんでした");
            }
            return Ok(());
        }
        self.run_to_start(id, text, images, "").await
    }

    fn phase(&self, id: &str, run: u64) -> Phase {
        match self.state().live_run(id, run) {
            None => Phase::Ended,
            Some(live) if live.ended => Phase::Ended,
            Some(live) if live.stopping => Phase::Stopping,
            Some(_) => Phase::Going,
        }
    }

    /// Whether to go on starting the turn; ends a run that was asked to stop.
    fn keep_going(&self, id: &str, run: u64) -> bool {
        match self.phase(id, run) {
            Phase::Going => true,
            Phase::Ended => false,
            Phase::Stopping => {
                self.finish(id, run, Status::Stopped, None);
                false
            }
        }
    }

    async fn execute(&self, id: &str, run: u64) -> anyhow::Result<()> {
        self.save(id).await?;
        let (meta, turn_key, text, images, context, reload) = {
            let mut state = self.state();
            let Some(live) = state.live_run(id, run) else {
                return Ok(());
            };
            let (key, context) = (live.turn_key.clone(), live.context.clone());
            let entry = state.entries.get_mut(id).context("no task")?;
            let reload = std::mem::take(&mut entry.reload);
            let meta = entry.meta.clone();
            let user = entry.live_turn().context("no turn")?["user"].clone();
            let images: Vec<Image> = serde_json::from_value(user["images"].clone())?;
            let text = user["text"].as_str().unwrap_or("").to_string();
            (meta, key, text, images, context, reload)
        };
        // Held for the whole turn, so that the server stays up.
        let _lease = self.server.lease().await?;
        if !self.keep_going(id, run) {
            return Ok(());
        }
        let mut input = input::build(
            &self.server,
            &text,
            &images,
            &self.attachments,
            &meta.workspace,
        )
        .await;
        if !context.is_empty() {
            input.insert(0, input::context_item(&context));
        }
        // The model and its account are read together: never authorize with another read.
        let choice = self
            .selection(meta.model.as_deref(), meta.effort.as_deref())
            .await?;
        if meta.session_id.is_some() && meta.account_key.is_none() {
            bail!("Codex のサインイン先を照合できません。新しいタスクを作成してください。");
        }
        if meta.account_key.is_some() && choice.account_key != meta.account_key {
            bail!("Codex のサインイン先が変わりました。新しいタスクを作成してください。");
        }
        // GP's Fast toggle was removed: a task saved with it on, or a thread started with the
        // priority tier, gets the standard tier for every turn, never a faster and costlier
        // one the user cannot see.
        let standard_tier = !meta.is_team() && !meta.is_subagent() && choice.fast;
        if !self.keep_going(id, run) {
            return Ok(());
        }
        let model = meta.model.clone();
        let effort = meta.effort.clone().filter(|effort| !effort.is_empty());
        let params = self.thread_params(&meta);
        let resume = |thread: &str| {
            let mut params = params.clone();
            params["threadId"] = thread.into();
            params["excludeTurns"] = true.into();
            params
        };
        let mut result = match &meta.session_id {
            Some(thread) => self.server.request("thread/resume", resume(thread)).await?,
            None => {
                let mut params = params.clone();
                params["ephemeral"] = false.into();
                params["serviceName"] = "agent_desk_tasks".into();
                self.server.request("thread/start", params).await?
            }
        };
        // A conversation still loaded keeps the config it was loaded with and ignores the
        // resume's, so a changed level would reach the model only as a weak update in the
        // middle of the conversation, and changed MCP servers not at all. Unloading it first
        // makes the resume apply them.
        if let Some(thread) = &meta.session_id {
            let stale = |result: &Value| {
                effort
                    .as_ref()
                    .is_some_and(|effort| result["reasoningEffort"].as_str() != Some(effort))
            };
            if reload || stale(&result) {
                self.server
                    .request("thread/unsubscribe", json!({ "threadId": thread }))
                    .await?;
                result = self.server.request("thread/resume", resume(thread)).await?;
                if stale(&result) {
                    bail!(
                        "Codex の会話に選択した推論レベルを反映できませんでした。新しいタスクを作成してください。"
                    );
                }
            }
        }
        if matches!(self.phase(id, run), Phase::Ended) {
            return Ok(());
        }
        let thread = result["thread"]["id"]
            .as_str()
            .filter(|thread| !thread.is_empty())
            .context("Codex の会話IDを取得できませんでした")?
            .to_string();
        if meta
            .session_id
            .as_ref()
            .is_some_and(|known| *known != thread)
        {
            bail!("Codex の会話IDが一致しません。新規会話へ切り替えず停止しました。");
        }
        {
            let mut state = self.state();
            state.sessions.insert(thread.clone(), id.to_string());
            let entry = state.entries.get_mut(id).context("no task")?;
            entry.meta.session_id = Some(thread.clone());
            entry.changed();
        }
        self.save(id).await?;
        if !self.keep_going(id, run) {
            return Ok(());
        }
        let mut turn_params = json!({
            "threadId": thread, "clientUserMessageId": turn_key, "input": input,
            "model": model, "effort": effort, "cwd": meta.workspace,
            "approvalPolicy": approval_policy(&meta),
            "sandboxPolicy": sandbox_policy(&meta.permission_mode, &meta.workspace),
        });
        if standard_tier {
            turn_params["serviceTierForTurn"] = "default".into();
        }
        let response = self.server.request("turn/start", turn_params).await?;
        let turn_id = response["turn"]["id"]
            .as_str()
            .filter(|turn| !turn.is_empty())
            .map(str::to_string);
        let (early, stopping, done) = {
            let mut state = self.state();
            let Some(live) = state.live_run(id, run).filter(|live| !live.ended) else {
                return Ok(());
            };
            let turn_id = turn_id.context("Codex のターンIDを取得できませんでした")?;
            if live
                .codex_turn
                .as_ref()
                .is_some_and(|known| *known != turn_id)
            {
                bail!("Codex のターンIDが一致しません");
            }
            live.codex_turn = Some(turn_id.clone());
            live.acknowledged = true;
            live.ready.send_if_modified(|ready| {
                let first = ready.is_none();
                if first {
                    *ready = Some(Ok(turn_id.clone()));
                }
                first
            });
            (
                live.early_completion.take(),
                live.stopping.then_some(turn_id),
                live.done.clone(),
            )
        };
        if let Some(completion) = early {
            self.notification("turn/completed", &completion);
        }
        self.publish(|state, events| state.task_event(id, events));
        if let Some(turn_id) = stopping
            && !matches!(self.phase(id, run), Phase::Ended)
        {
            self.server
                .request(
                    "turn/interrupt",
                    json!({ "threadId": thread, "turnId": turn_id }),
                )
                .await?;
        }
        done.cancelled().await;
        Ok(())
    }

    /// The parameters `thread/start` and `thread/resume` share.
    fn thread_params(&self, meta: &Meta) -> Value {
        let mut instructions = vec![(self.instructions)(meta), meta.instructions.clone()];
        instructions.extend(
            self.mcp_guidance
                .iter()
                .filter(|(name, _)| meta.mcp_servers.contains_key(name))
                .map(|(_, text)| text.clone()),
        );
        instructions.retain(|text| !text.is_empty());
        let mut config = json!({
            "mcp_servers": meta.mcp_servers,
            // Background workers report to their owner: they must not wait for a form nobody
            // sees.
            "features.default_mode_request_user_input": !meta.is_subagent() && !meta.is_team_child(),
            "features.multi_agent": false, "features.goals": false, "features.hooks": false,
            "features.plugins": false, "web_search": "cached", "features.shell_tool": true,
            "features.unified_exec": true,
        });
        // The chosen level must be the conversation's own: sent only with turn/start, it
        // reaches the model as a mid-conversation update that applies weakly (measured with
        // the old app: max behaved like medium to high). It is not saved with the
        // conversation, so every resume passes it.
        if let Some(effort) = meta.effort.as_ref().filter(|effort| !effort.is_empty()) {
            config["model_reasoning_effort"] = effort.as_str().into();
        }
        json!({
            "model": meta.model, "cwd": meta.workspace, "sandbox": meta.permission_mode,
            "approvalPolicy": approval_policy(meta),
            "developerInstructions": instructions.join("\n\n"), "config": config,
        })
    }

    /// Adds instructions to the running turn; false when there is none to add them to.
    pub async fn steer(&self, id: &str, text: &str, images: Vec<Image>) -> anyhow::Result<bool> {
        let (run, ready, workspace, thread_of) = {
            let state = self.state();
            let Some(live) = state.live.get(id) else {
                return Ok(false);
            };
            if live.ended || live.stopping {
                return Ok(false);
            }
            let entry = state
                .entries
                .get(id)
                .context("Codex タスクが見つかりません")?;
            (
                live.run,
                live.ready.subscribe(),
                entry.meta.workspace.clone(),
                id.to_string(),
            )
        };
        let _lease = self.server.lease().await?;
        let input = input::build(&self.server, text, &images, &self.attachments, &workspace).await;
        let Ok(turn_id) = wait_ready(ready).await else {
            return Ok(false);
        };
        let (thread, turn_key) = {
            let mut state = self.state();
            let thread = state
                .entries
                .get(&thread_of)
                .and_then(|entry| entry.meta.session_id.clone());
            match (state.live_run(id, run), thread) {
                (Some(live), Some(thread)) if !live.ended && !live.stopping => {
                    (thread, live.turn_key.clone())
                }
                _ => return Ok(false),
            }
        };
        // Our ID lets Codex tell this message apart. A failure is never retried: it may have
        // arrived.
        let message = Uuid::new_v4().to_string();
        self.server
            .request(
                "turn/steer",
                json!({
                    "threadId": thread, "expectedTurnId": turn_id,
                    "clientUserMessageId": message, "input": input,
                }),
            )
            .await?;
        let item =
            json!({ "type": "steer", "id": message, "text": text, "images": images, "at": now() });
        self.add_item(id, &turn_key, item)?;
        self.save(id).await?;
        Ok(true)
    }

    /// Adds an item to a turn and shows it. The turn may have ended meanwhile.
    fn add_item(&self, id: &str, turn_key: &str, item: Value) -> anyhow::Result<()> {
        let _writing = lock(&self.writing);
        let loaded = match self.state().entries.get(id) {
            None => return Ok(()),
            Some(entry) => entry.turns.is_some(),
        };
        let from_disk = if loaded {
            None
        } else {
            Some(self.files.load_turns(id)?)
        };
        self.publish(|state, events| {
            let Some(entry) = state.entries.get_mut(id) else {
                return;
            };
            if entry.turns.is_none() {
                entry.turns = from_disk;
            }
            let Some(turn) = entry
                .turns
                .as_mut()
                .and_then(|turns| turns.iter_mut().rev().find(|turn| turn["id"] == turn_key))
            else {
                return;
            };
            if let Some(items) = turn["items"].as_array_mut() {
                items.push(item);
                events.push(Event::Turn {
                    task_id: id.to_string(),
                    turn: turn.clone(),
                });
                entry.changed();
            }
        });
        Ok(())
    }

    // ------------------------------------------------------------- from Codex

    fn notification(&self, method: &str, params: &Value) {
        enum After {
            Nothing,
            Save(String),
            Complete(Completion),
            Interrupt {
                id: String,
                run: u64,
                refusal: String,
            },
        }
        let after = self.publish(|state, events| {
            let Some(id) = params["threadId"]
                .as_str()
                .and_then(|thread| state.sessions.get(thread))
                .cloned()
            else {
                return After::Nothing;
            };
            let Some(live) = state.live.get_mut(&id).filter(|live| !live.ended) else {
                return After::Nothing;
            };
            let run = live.run;
            let incoming = params["turnId"]
                .as_str()
                .or_else(|| params["turn"]["id"].as_str());
            if let (Some(ours), Some(theirs)) = (&live.codex_turn, incoming)
                && ours != theirs
            {
                return After::Nothing;
            }
            let model = state.entries.get(&id).and_then(|entry| entry.meta.model.clone());
            match method {
                "turn/started" => {
                    if let Some(turn) = params["turn"]["id"].as_str() {
                        live.codex_turn = Some(turn.to_string());
                        let turn = turn.to_string();
                        live.ready.send_if_modified(|ready| {
                            let first = ready.is_none();
                            if first {
                                *ready = Some(Ok(turn));
                            }
                            first
                        });
                    }
                    After::Nothing
                }
                "thread/tokenUsage/updated" => {
                    if live.accounting.observe(&params["tokenUsage"]) {
                        live.usage = Some(params["tokenUsage"].clone());
                    }
                    After::Nothing
                }
                "model/rerouted" if params["toModel"].as_str() != model.as_deref() => {
                    // The user chose this model: no silent change to another.
                    let refusal = format!(
                        "Codex が別のモデル（{}）へ切り替えたため停止しました。モデルを確認してから再開してください。",
                        params["toModel"].as_str().unwrap_or("不明")
                    );
                    live.refusal = Some(refusal.clone());
                    if let Some(entry) = state.entries.get_mut(&id) {
                        if let Some(items) = entry
                            .live_turn()
                            .and_then(|turn| turn["items"].as_array_mut())
                        {
                            items.push(json!({
                                "type": "notice", "id": Uuid::new_v4().to_string(),
                                "level": "warning", "text": refusal,
                            }));
                            entry.changed();
                        }
                        state.turn_event(&id, events);
                    }
                    After::Interrupt { id, run, refusal }
                }
                "serverRequest/resolved" => {
                    let key = request_key(&params["requestId"]);
                    state.permissions.retain(|permission| permission.key != key);
                    state.task_event(&id, events);
                    After::Nothing
                }
                "turn/completed" => {
                    if !live.acknowledged {
                        live.early_completion = Some(params.clone());
                        return After::Nothing;
                    }
                    let (refusal, stopping) = (live.refusal.clone(), live.stopping);
                    if let Some(items) = params["turn"]["items"].as_array()
                        && let Some(turn_items) = state
                            .entries
                            .get_mut(&id)
                            .and_then(Entry::live_turn)
                            .and_then(|turn| turn["items"].as_array_mut())
                    {
                        for item in items {
                            items::apply(turn_items, "item/completed", &json!({ "item": item }), now());
                        }
                    }
                    let reported = params["turn"]["status"].as_str();
                    let status = if refusal.is_some() {
                        Status::Error
                    } else if stopping || reported == Some("interrupted") {
                        Status::Stopped
                    } else if reported == Some("completed") {
                        Status::Done
                    } else {
                        Status::Error
                    };
                    let message = refusal.or_else(|| {
                        params["turn"]["error"]["message"].as_str().map(str::to_string)
                    });
                    match self.begin_finish(state, &id, run, status, message) {
                        Some(completion) => After::Complete(completion),
                        None => After::Nothing,
                    }
                }
                "error" if params["willRetry"] != true => {
                    let message = params["error"]["message"]
                        .as_str()
                        .unwrap_or("Codex でエラーが発生しました")
                        .to_string();
                    match self.begin_finish(state, &id, run, Status::Error, Some(message)) {
                        Some(completion) => After::Complete(completion),
                        None => After::Nothing,
                    }
                }
                _ => {
                    let Some(entry) = state.entries.get_mut(&id) else {
                        return After::Nothing;
                    };
                    let applied = entry
                        .live_turn()
                        .and_then(|turn| turn["items"].as_array_mut())
                        .is_some_and(|turn_items| items::apply(turn_items, method, params, now()));
                    if !applied {
                        return After::Nothing;
                    }
                    entry.changed();
                    if let Some(live) = state.live.get_mut(&id) {
                        self.schedule_publish(&id, live);
                    }
                    After::Save(id)
                }
            }
        });
        match after {
            After::Nothing => {}
            After::Save(id) => self.schedule_save(&id, SAVE_DELAY),
            After::Complete(completion) => self.spawn_completion(completion),
            After::Interrupt { id, run, refusal } => {
                let runner = self.arc();
                let interrupt =
                    json!({ "threadId": params["threadId"], "turnId": params["turnId"] });
                tokio::spawn(async move {
                    if let Err(error) = runner.server.request("turn/interrupt", interrupt).await {
                        runner.finish(&id, run, Status::Error, Some(format!("{refusal} {error}")));
                    }
                });
            }
        }
    }

    /// A request from the work server: approvals, questions and anything else it may ask.
    fn client_request(&self, server: &AppServer, request: Value, method: &str, params: &Value) {
        let answer = self.publish(|state, events| {
            let id = params["threadId"]
                .as_str()
                .and_then(|thread| state.sessions.get(thread))
                .cloned();
            let meta = id
                .as_ref()
                .and_then(|id| state.entries.get(id))
                .map(|entry| &entry.meta);
            let live = id.as_ref().and_then(|id| state.live.get(id));
            let current = live.is_some_and(|live| {
                !live.ended
                    && !live.stopping
                    && live
                        .codex_turn
                        .as_ref()
                        .is_none_or(|turn| params["turnId"].as_str() == Some(turn))
            });
            let key = request_key(&request);
            if method == "item/tool/requestUserInput" {
                // Background workers report blockers to their owner; they must not wait for a
                // hidden form.
                let background = meta.is_none_or(|meta| meta.is_subagent() || meta.is_team_child());
                let (Some(id), false) = (id, background || !current) else {
                    return Some(Ok(json!({ "answers": {} })));
                };
                state.permissions.retain(|permission| permission.key != key);
                state.permissions.push(Permission {
                    view: json!({
                        "requestId": key, "kind": "user-input", "title": "Codex からの質問",
                        "questions": params["questions"],
                    }),
                    key,
                    raw: request.clone(),
                    task: id.clone(),
                    kind: Kind::UserInput,
                });
                state.task_event(&id, events);
                events.push(Event::Approval { task_id: id });
                return None;
            }
            // Codex asks before an MCP tool call outside full access; Agent Planet's own tools
            // are already the user's choice.
            if method == "mcpServer/elicitation/request"
                && params["_meta"]["codex_approval_kind"] == "mcp_tool_call"
                && params["serverName"]
                    .as_str()
                    .is_some_and(|name| self.trusted_mcp.iter().any(|trusted| trusted == name))
                && live.is_some_and(|live| !live.ended && !live.stopping)
                && meta.is_some_and(|meta| !meta.is_subagent())
            {
                return Some(Ok(json!({ "action": "accept" })));
            }
            let kind = match method {
                "item/commandExecution/requestApproval" => Kind::Command,
                "item/fileChange/requestApproval" => Kind::File,
                _ => return Some(Err("Agent Planet does not expose this client operation")),
            };
            let refused = !current
                || meta.is_none_or(|meta| {
                    meta.permission_mode == "read-only" || meta.permission_policy == "deny"
                });
            let (Some(id), false) = (id, refused) else {
                return Some(Ok(json!({ "decision": "decline" })));
            };
            let text = |key: &str| params[key].as_str().filter(|text| !text.is_empty());
            let title = text("command").unwrap_or(if kind == Kind::File {
                "ファイル変更の承認"
            } else {
                "コマンドの承認"
            });
            let details = params["reason"]
                .as_str()
                .or_else(|| params["cwd"].as_str())
                .unwrap_or("");
            state.permissions.retain(|permission| permission.key != key);
            state.permissions.push(Permission {
                view: json!({
                    "requestId": key,
                    "kind": if kind == Kind::File { "file" } else { "command" },
                    "title": title, "details": details,
                }),
                key,
                raw: request.clone(),
                task: id.clone(),
                kind,
            });
            state.task_event(&id, events);
            events.push(Event::Approval { task_id: id });
            None
        });
        let sent = match answer {
            None => return,
            Some(Ok(result)) => server.respond(&request, result),
            Some(Err(message)) => server.reject(&request, -32601, message),
        };
        if let Err(error) = sent {
            tracing::warn!("cannot answer Codex: {error}");
        }
    }

    pub fn respond_permission(
        &self,
        id: &str,
        request_id: &str,
        decision: &str,
    ) -> anyhow::Result<()> {
        if !["accept", "decline", "cancel"].contains(&decision) {
            bail!("承認の選択が不正です");
        }
        self.publish(|state, events| {
            let at = self.open_request(state, id, request_id, "この承認はすでに終了しています")?;
            if state.permissions[at].kind == Kind::UserInput {
                bail!("この質問には回答を送信してください");
            }
            let meta = &state
                .entries
                .get(id)
                .context("Codex タスクが見つかりません")?
                .meta;
            if meta.permission_mode == "read-only" || meta.permission_policy == "deny" {
                bail!("この担当では権限を拡張できません");
            }
            self.server
                .respond(&state.permissions[at].raw, json!({ "decision": decision }))?;
            state.permissions.remove(at);
            state.task_event(id, events);
            Ok(())
        })
    }

    /// The pending request of a task, if it can still be answered.
    fn open_request(
        &self,
        state: &State,
        id: &str,
        request_id: &str,
        gone: &'static str,
    ) -> anyhow::Result<usize> {
        let at = state
            .permissions
            .iter()
            .position(|permission| permission.key == request_id && permission.task == id);
        let open = state
            .live
            .get(id)
            .is_some_and(|live| !live.ended && !live.stopping);
        match at {
            Some(at) if open => Ok(at),
            _ => bail!(gone),
        }
    }

    /// Answers a question. An empty map dismisses the whole prompt; anything else must answer
    /// every question. Answers are not saved: some are secrets.
    pub fn respond_user_input(
        &self,
        id: &str,
        request_id: &str,
        answers: &Value,
    ) -> anyhow::Result<()> {
        const GONE: &str = "この質問はすでに終了しています";
        self.publish(|state, events| {
            let at = self.open_request(state, id, request_id, GONE)?;
            let permission = &state.permissions[at];
            if permission.kind != Kind::UserInput {
                bail!(GONE);
            }
            let answers = answers.as_object().context("回答の形式が不正です")?;
            let questions = permission.view["questions"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if !answers.is_empty()
                && (answers.len() != questions.len()
                    || !questions
                        .iter()
                        .all(|question| valid_answer(question, answers)))
            {
                bail!("すべての質問に有効な回答を入力してください");
            }
            let response: Map<String, Value> = answers
                .iter()
                .map(|(key, value)| (key.clone(), json!({ "answers": value["answers"] })))
                .collect();
            self.server
                .respond(&permission.raw, json!({ "answers": response }))?;
            state.permissions.remove(at);
            state.task_event(id, events);
            Ok(())
        })
    }

    // ------------------------------------------------------------- ending

    /// Ends a run: marks it, answers what is pending and records the outcome in memory. The
    /// rest (saving, telling the windows) is `complete`. Nothing may change the turn after
    /// this.
    fn begin_finish(
        &self,
        state: &mut State,
        id: &str,
        run: u64,
        status: Status,
        message: Option<String>,
    ) -> Option<Completion> {
        let live = state.live_run(id, run).filter(|live| !live.ended)?;
        live.ended = true;
        let message = message.filter(|message| !message.is_empty());
        let failure = message.clone();
        live.ready.send_if_modified(|ready| {
            let first = ready.is_none();
            if first {
                *ready =
                    Some(Err(failure.unwrap_or_else(|| {
                        "Codex への送信を確認できませんでした".into()
                    })));
            }
            first
        });
        let usage = live.usage.take();
        let priced = live.baseline_known && live.refusal.is_none();
        let rejected = live.accounting.latest_rejected;
        let (dismissed, kept): (Vec<Permission>, Vec<Permission>) =
            std::mem::take(&mut state.permissions)
                .into_iter()
                .partition(|permission| permission.task == id);
        state.permissions = kept;
        for permission in dismissed {
            // The process may be gone already.
            let _ = self.server.respond(&permission.raw, permission.dismissal());
        }
        let entry = state.entries.get_mut(id)?;
        let model = entry.meta.model.clone().unwrap_or_default();
        let ended = now();
        entry.meta.status = status.name().into();
        entry.meta.updated_at = ended;
        let accounting = &state.live.get(id)?.accounting;
        let turns = entry.turns.get_or_insert_default();
        let (turn, earlier) = turns.split_last_mut()?;
        turn["status"] = match status {
            Status::Done => "done",
            Status::Stopped => "cancelled",
            Status::Error => "error",
        }
        .into();
        turn["stopReason"] = status.name().into();
        turn["error"] = match &message {
            Some(message) => json!({ "message": message }),
            None => Value::Null,
        };
        turn["endedAt"] = ended.into();
        // Old estimates stay as they were; totals that include them are marked.
        if earlier.iter().any(|turn| usage::is_legacy(&turn["usage"])) {
            turn["previousLegacyEstimate"] = true.into();
        }
        let mut score = Score::UNKNOWN;
        if priced
            && usage
                .as_ref()
                .is_some_and(|usage| !usage["total"].is_null())
        {
            let started = turn["startedAt"].as_i64().unwrap_or(ended);
            if let Some((summary, counted)) = accounting.summarize(&self.price, &model, started) {
                turn["usage"] = summary;
                score = counted;
            }
        }
        // A rejected last total cannot be the next turn's baseline.
        entry.meta.token_total = match &usage {
            Some(usage) if !rejected => usage["total"].clone(),
            _ => Value::Null,
        };
        if let Some(last) = usage.as_ref().map(|usage| &usage["last"])
            && last.is_object()
        {
            entry.meta.usage = Some(json!({
                "used": last["totalTokens"].as_u64().unwrap_or(0),
                "size": usage.as_ref().and_then(|usage| usage["modelContextWindow"].as_u64()).unwrap_or(0),
            }));
        }
        let total = entry.meta.score.unwrap_or_default().plus(score);
        entry.meta.score = Some(total);
        turn["totalScore"] = json!(total);
        entry.changed();
        Some(Completion {
            id: id.to_string(),
            run,
            status,
        })
    }

    fn finish(&self, id: &str, run: u64, status: Status, message: Option<String>) {
        let completion =
            self.publish(|state, _| self.begin_finish(state, id, run, status, message));
        if let Some(completion) = completion {
            self.spawn_completion(completion);
        }
    }

    fn spawn_completion(&self, completion: Completion) {
        let runner = self.arc();
        tokio::spawn(async move { runner.complete(completion).await });
    }

    /// Saves an ended turn, then shows it as ended.
    async fn complete(&self, completion: Completion) {
        let Completion {
            id,
            run,
            mut status,
        } = completion;
        if let Err(error) = self.save(&id).await {
            tracing::warn!("Codex task: {error:#}");
            if let Some(entry) = self.state().entries.get_mut(&id) {
                if let Some(turn) = entry.live_turn() {
                    turn["error"] = json!({ "message": format!("Codex の実行記録を保存できませんでした: {error:#}") });
                    turn["status"] = "error".into();
                }
                entry.meta.status = "error".into();
                entry.changed();
            }
            status = Status::Error;
            self.schedule_save(&id, SAVE_DELAY);
        }
        let turn = {
            let state = self.state();
            state
                .entries
                .get(&id)
                .and_then(|entry| entry.turns.as_ref())
                .and_then(|turns| turns.last().cloned())
        };
        // Saving dropped nothing yet: the run was still live. Read the turn back if a later
        // write did.
        let turn = turn.or_else(|| self.turns(&id).ok().and_then(|mut turns| turns.pop()));
        let done = self.publish(|state, events| {
            let live = match state.live.get(&id) {
                Some(live) if live.run == run => state.live.remove(&id),
                _ => None,
            }?;
            if let Some(entry) = state.entries.get_mut(&id)
                && !entry.dirty
            {
                entry.turns = None;
            }
            state.task_event(&id, events);
            if let Some(turn) = turn {
                events.push(Event::Turn {
                    task_id: id.clone(),
                    turn,
                });
            }
            events.push(Event::Finished {
                task_id: id.clone(),
                status: status.name(),
            });
            Some(live.done)
        });
        if let Some(done) = done {
            done.cancel();
        }
    }

    fn server_stopped(&self, error: &str, idle: bool) {
        let completions = self.publish(|state, events| {
            if idle {
                // Expected: the list stays for the windows, but reads in flight are void.
                state.model_generation += 1;
            } else {
                state.invalidate_models(events);
            }
            let running: Vec<(String, u64)> = state
                .live
                .iter()
                .map(|(id, live)| (id.clone(), live.run))
                .collect();
            running
                .into_iter()
                .filter_map(|(id, run)| {
                    self.begin_finish(state, &id, run, Status::Error, Some(error.to_string()))
                })
                .collect::<Vec<_>>()
        });
        for completion in completions {
            self.spawn_completion(completion);
        }
    }

    /// Stops a task's turn and waits until it has ended.
    pub async fn stop(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let (turn, done) = {
            let mut state = self.state();
            let thread = state
                .entries
                .get(id)
                .and_then(|entry| entry.meta.session_id.clone());
            let Some(live) = state.live.get_mut(id) else {
                return Ok(state.summary(id));
            };
            live.stopping = true;
            let turn = match (&live.codex_turn, thread) {
                (Some(turn), Some(thread)) if !live.ended => {
                    Some(json!({ "threadId": thread, "turnId": turn }))
                }
                _ => None,
            };
            (turn, live.done.clone())
        };
        if let Some(interrupt) = turn {
            self.server.request("turn/interrupt", interrupt).await?;
        }
        if tokio::time::timeout(self.stop_timeout, done.cancelled())
            .await
            .is_err()
        {
            bail!("Codex の停止完了を確認できませんでした");
        }
        Ok(self.get(id))
    }

    /// Stops every turn and the work server, and saves what is not saved.
    pub async fn shutdown(&self) {
        let running: Vec<String> = {
            let mut state = self.state();
            state.closing = true;
            state.live.keys().cloned().collect()
        };
        let mut stops = tokio::task::JoinSet::new();
        for id in running {
            let runner = self.arc();
            stops.spawn(async move {
                if let Err(error) = runner.stop(&id).await {
                    tracing::warn!("Codex shutdown: {error}");
                }
            });
        }
        stops.join_all().await;
        self.server.stop().await;
        let remaining: Vec<CancellationToken> = self
            .state()
            .live
            .values()
            .map(|live| live.done.clone())
            .collect();
        for done in remaining {
            let _ = tokio::time::timeout(self.stop_timeout, done.cancelled()).await;
        }
        let ids = self.state().order.clone();
        for id in ids {
            if let Err(error) = self.save(&id).await {
                tracing::warn!("Codex shutdown: {error:#}");
            }
        }
    }
}

/// What is left to do after a run was marked as ended.
struct Completion {
    id: String,
    run: u64,
    status: Status,
}

/// Lifts the "settings are changing" mark when dropped.
struct Configuring<'a> {
    runner: &'a Runner,
    id: String,
}

impl Drop for Configuring<'_> {
    fn drop(&mut self) {
        self.runner.state().configuring.remove(&self.id);
    }
}

async fn wait_ready(mut ready: Ready) -> Result<String, String> {
    match ready.wait_for(Option::is_some).await {
        Ok(value) => value
            .clone()
            .unwrap_or_else(|| Err("Codex への送信を確認できませんでした".into())),
        Err(_) => Err("Codex への送信状態を確認できません".into()),
    }
}

fn valid_answer(question: &Value, answers: &Map<String, Value>) -> bool {
    let Some(given) = question["id"]
        .as_str()
        .and_then(|id| answers.get(id))
        .and_then(|answer| answer["answers"].as_array())
    else {
        return false;
    };
    let [answer] = given.as_slice() else {
        return false;
    };
    let Some(answer) = answer.as_str().filter(|answer| !answer.trim().is_empty()) else {
        return false;
    };
    match question["options"].as_array() {
        Some(options) if !options.is_empty() && question["isOther"] != true => {
            options.iter().any(|option| option["label"] == answer)
        }
        _ => true,
    }
}
