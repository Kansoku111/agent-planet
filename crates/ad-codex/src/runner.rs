//! GP tasks: Codex runs them and keeps their conversations; Agent Planet keeps what the windows
//! show, who owns each task and when it was used. The old app's codex-runner.js.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use ad_core::attachments::is_image_file;
use ad_core::clip;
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
use crate::timing::Timing;
use crate::usage::{self, Accumulator, Price, Score};

mod ending;
mod from_codex;
mod turns;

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
    pub handoff: Option<ad_core::handoff::Handoff>,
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
    /// The custom model the task runs as (`Meta::custom`).
    pub custom: Option<String>,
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
    /// `Some(None)` ends the custom model.
    pub custom: Option<Option<String>>,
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
    handoff: bool,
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
    /// Time breakdown of the turn in progress.
    timing: Timing,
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

    // Either the notification or the response to turn/start can arrive first.
    fn received_handoff(&mut self) -> bool {
        let received = ad_core::handoff::Handoff::accepted(&mut self.meta.extra);
        if received {
            self.changed();
        }
        received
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
    /// When Codex asked, for keeping the wait out of tool time.
    since: i64,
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

/// The task cannot take this yet: a turn or a settings change is under way. Callers that retry
/// match this type; its text is only what the user reads.
#[derive(Debug)]
pub enum Busy {
    /// A turn is running: a message goes to it as more instructions.
    Running,
    /// The settings are being changed: a turn waits for it.
    Configuring,
    /// A settings change waits for the turn, or for the other change, to end.
    Settings,
}

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Busy::Running => "作業中です。追加指示として送ってください",
            Busy::Configuring => "設定の変更が終わってから送信してください",
            Busy::Settings => "作業が終わってから設定を変更してください",
        })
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

/// The app's uploaded pictures that a task holds: its messages' and those added to a running
/// turn (`steer` items).
fn uploaded_files(turns: &[Value]) -> Vec<String> {
    turns
        .iter()
        .flat_map(|turn| {
            let sent = turn["user"]["images"].as_array().into_iter().flatten();
            let added = turn["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| item["type"] == "steer")
                .flat_map(|item| item["images"].as_array().into_iter().flatten());
            sent.chain(added)
        })
        .filter_map(|image| image["file"].as_str())
        .filter(|file| is_image_file(file))
        .map(str::to_string)
        .collect()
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
            custom: new.custom,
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
            extra: ad_core::handoff::Handoff::extra(new.handoff),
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
            custom: None,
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
            || patch.mcp_servers.is_some()
            || patch.custom.is_some();
        let _configuring = {
            let mut state = self.state();
            if !state.entries.contains_key(id) {
                bail!("Codex タスクが見つかりません");
            }
            if config_change {
                if state.live.contains_key(id) || state.configuring.contains(id) {
                    return Err(Busy::Settings.into());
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
            if let Some(custom) = &patch.custom {
                // Its guidance is part of what the conversation was loaded with.
                entry.reload |= meta.custom != *custom;
                meta.custom = custom.clone();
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
                if patch.custom.is_some() {
                    meta.custom = before.custom;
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
        // Stopped, and `configuring` keeps a new turn out: these are all of its pictures.
        let pictures = match self.turns(id) {
            Ok(turns) => uploaded_files(&turns),
            Err(error) => {
                tracing::warn!("cannot read a Codex task's pictures: {error:#}");
                Vec::new()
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
        // The index no longer names the task, so its record is not loaded again either way.
        for file in pictures {
            if let Err(error) = std::fs::remove_file(self.attachments.join(&file))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!("cannot delete the uploaded picture {file}: {error}");
            }
        }
        self.publish(|_, events| events.push(Event::Removed(id.to_string())));
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_holds_its_sent_and_steered_uploads_only() {
        let id = "0a1b2c3d-0000-4000-8000-000000000001";
        let turns = vec![
            json!({
                "user": { "images": [{ "file": format!("{id}.png") }, { "file": "../x.png" }] },
                "items": [],
            }),
            json!({
                "user": { "images": [] },
                "items": [
                    { "type": "agent", "text": "ok" },
                    { "type": "steer", "images": [{ "file": format!("{id}.jpg") }] },
                ],
            }),
        ];
        assert_eq!(
            uploaded_files(&turns),
            [format!("{id}.png"), format!("{id}.jpg")]
        );
        for bad in ["../outside.png", "a/b.png", "shot.png", "x.exe", ".png"] {
            assert!(!is_image_file(bad), "{bad}");
        }
    }
}
