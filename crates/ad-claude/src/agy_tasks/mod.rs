//! AGY tasks: Antigravity's own agent, run by the user's `agy acp` (the Agent Client Protocol)
//! with Agent Planet as its window. AGY plans, calls its tools and asks for permissions itself;
//! the app shows the conversation, passes on the user's messages and answers, and may mount MCP
//! servers of its own (a team's tools for a leader). The Antigravity terms allow exactly this:
//! the unmodified harness behind a third-party UI over ACP. Its model is never taken out of it
//! to drive another agent loop.
//!
//! One `agy acp` process per task while it is in use, closed after a while without work.
//! Every turn's items are kept in memory and saved at its milestones (its start, a question, an
//! answer, its end); text streamed in between is only saved at the end.

pub mod conn;
pub mod items;
pub mod store;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use ad_core::attachments::is_image_file;
use anyhow::{Context as _, bail};
use base64::Engine as _;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::launch::{self, Env};
use crate::usage::{Pricer, Score, Tokens, agy_score};
use conn::{Conn, Incoming};
pub use store::{FULL_ACCESS, MODES, Meta};

const NEW_TITLE: &str = "新しいタスク";
const NOT_FOUND: &str = "AGY タスクが見つかりません";
const PUBLISH_DELAY: Duration = Duration::from_millis(60);

/// What the runner tells the app. Delivered in the order things happened; the receiver must not
/// call back into the runner, except to read it.
#[derive(Clone, Debug)]
pub enum Event {
    /// A task's summary changed.
    Task(Value),
    Turn {
        task_id: String,
        turn: Value,
    },
    Removed(String),
    /// AGY asks the user something.
    Approval {
        task_id: String,
    },
    /// A turn ended: `done`, `stopped` or `error`.
    Finished {
        task_id: String,
        status: &'static str,
        /// What went wrong, for `error`: by the time the event is handled, another turn may
        /// be the task's last.
        error: Option<String>,
    },
}

pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;
/// The user's agy and the environment to run it in, or why it cannot run now (AI credits on,
/// not installed). Asked at each start, so that a changed setting applies at once.
pub type Launch = Arc<dyn Fn() -> anyhow::Result<(PathBuf, Env)> + Send + Sync>;
/// The user's custom instructions for AGY, for one task. Called with no lock held.
pub type Instructions = Arc<dyn Fn(&Meta) -> String + Send + Sync>;

pub struct Options {
    pub data_home: PathBuf,
    pub attachments: PathBuf,
    pub launch: Launch,
    pub instructions: Instructions,
    pub pricer: Arc<dyn Pricer>,
    /// MCP servers whose tool calls are allowed without asking: Agent Planet's own, whose use
    /// the user chose by starting the team.
    pub trusted_mcp: Vec<String>,
    pub sink: Sink,
    pub request_timeout: Duration,
    pub stop_timeout: Duration,
    /// How long an idle task's agy stays open for its next message.
    pub idle: Duration,
}

impl Options {
    pub fn timing_defaults() -> (Duration, Duration, Duration) {
        (
            Duration::from_secs(90),
            Duration::from_secs(10),
            Duration::from_secs(600),
        )
    }
}

/// An image of a message: one of the app's own attachments.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Image {
    pub file: String,
    pub mime_type: String,
    pub name: String,
}

#[derive(Clone, Debug, Default)]
pub struct NewTask {
    pub handoff: Option<ad_core::handoff::Handoff>,
    pub workspace: String,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub instructions: String,
    pub mcp_servers: Vec<Value>,
    pub team: Option<Value>,
    /// The custom model (`custom:<id>`) the task runs as; `model` is its orchestrator.
    pub custom: Option<String>,
}

/// What `update` changes; `None` leaves a field as it is. An empty model is AGY's own choice.
#[derive(Clone, Debug, Default)]
pub struct Patch {
    pub title: Option<String>,
    pub archived: Option<bool>,
    pub pinned: Option<bool>,
    pub model: Option<String>,
    pub mode: Option<String>,
    pub instructions: Option<String>,
    pub mcp_servers: Option<Vec<Value>>,
    /// `Some(None)` ends the custom model.
    pub custom: Option<Option<String>>,
}

/// The task is working; a message waits for the user or the team to send it again.
#[derive(Debug)]
pub struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AGY タスクは作業中です。終わってから送ってください。")
    }
}

impl std::error::Error for Busy {}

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

#[derive(Clone)]
struct Session {
    conn: Arc<Conn>,
    id: String,
    model: Option<String>,
}

struct Run {
    run: u64,
    handoff: bool,
    /// The turn's index in the task's turns.
    turn: usize,
    stopping: bool,
    /// Our ID of each open question, and agy's request ID to answer.
    asks: HashMap<String, Value>,
    done: watch::Sender<bool>,
    timing: AcpTiming,
}

/// The time breakdown of one AGY turn over ACP. ACP reports no times, so these are the moments
/// its updates and permission requests arrived (the `now` already read for the items); nothing
/// is read per chunk beyond that. Request count and retries cannot be known over ACP and stay
/// 0. Approval waits pause the tool, so they are not counted in its time.
#[derive(Debug)]
struct AcpTiming {
    /// When the model request now awaited began: the turn start, or the end of the last reply
    /// or tool.
    request_start: i64,
    awaiting_output: bool,
    ttft: i64,
    generation: i64,
    /// First and last chunk of the reply now streaming; ACP marks no end of a reply, so a
    /// reply lasts until the tool call it announced (or the turn's end).
    reply_start: Option<i64>,
    reply_last: i64,
    /// Tool calls seen this turn, by AGY's toolCallId.
    tools: HashMap<String, ToolRun>,
    /// The tool each permission request waits for, by our request ID.
    waits: HashMap<String, String>,
}

#[derive(Debug, Default)]
struct ToolRun {
    /// Start of the stretch the tool has been running; None while waiting for approval or done.
    running: Option<i64>,
    /// Stretches the tool ran, with approval waits left out.
    spans: Vec<(i64, i64)>,
    waiting: bool,
    done: bool,
}

impl AcpTiming {
    fn new(started: i64) -> AcpTiming {
        AcpTiming {
            request_start: started,
            awaiting_output: true,
            ttft: 0,
            generation: 0,
            reply_start: None,
            reply_last: started,
            tools: HashMap::new(),
            waits: HashMap::new(),
        }
    }

    fn on_update(&mut self, update: &Value, now: i64) {
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk" | "agent_thought_chunk") => {
                if update["content"]["text"]
                    .as_str()
                    .is_some_and(|text| !text.is_empty())
                {
                    self.chunk(now);
                }
            }
            Some("tool_call" | "tool_call_update") => self.tool_update(update, now),
            _ => {}
        }
    }

    /// A text or thought chunk of the reply streamed in.
    fn chunk(&mut self, now: i64) {
        if self.awaiting_output {
            self.ttft += (now - self.request_start).max(0);
            self.awaiting_output = false;
        }
        self.reply_start.get_or_insert(now);
        self.reply_last = now;
    }

    fn close_reply(&mut self) {
        if let Some(start) = self.reply_start.take() {
            self.generation += (self.reply_last - start).max(0);
        }
    }

    fn tool_update(&mut self, update: &Value, now: i64) {
        let id = update["toolCallId"].as_str().unwrap_or("").to_string();
        let status = update["status"].as_str().unwrap_or("");
        if !self.tools.contains_key(&id) {
            // A call arriving with no reply text was the reply's output.
            if self.awaiting_output {
                self.ttft += (now - self.request_start).max(0);
                self.awaiting_output = false;
            }
            self.close_reply();
            self.tools.insert(
                id.clone(),
                ToolRun {
                    running: Some(now),
                    ..ToolRun::default()
                },
            );
        }
        let Some(tool) = self.tools.get_mut(&id) else {
            return;
        };
        if tool.done {
            return;
        }
        if matches!(status, "completed" | "failed") {
            if let Some(start) = tool.running.take() {
                tool.spans.push((start, now));
            }
            tool.waiting = false;
            tool.done = true;
            self.after_tools(now);
        }
    }

    /// AGY asked for permission for `call`; the tool is not running while the user decides.
    fn ask(&mut self, call: &Value, request_id: &str, now: i64) {
        let id = call["toolCallId"].as_str().unwrap_or("").to_string();
        if !self.tools.contains_key(&id) {
            if self.awaiting_output {
                self.ttft += (now - self.request_start).max(0);
                self.awaiting_output = false;
            }
            self.close_reply();
            self.tools.insert(
                id.clone(),
                ToolRun {
                    running: Some(now),
                    ..ToolRun::default()
                },
            );
        }
        if let Some(tool) = self.tools.get_mut(&id)
            && !tool.done
            && !tool.waiting
        {
            if let Some(start) = tool.running.take() {
                tool.spans.push((start, now));
            }
            tool.waiting = true;
        }
        self.waits.insert(request_id.to_string(), id);
    }

    /// The user (or the app) answered the permission request.
    fn answered(&mut self, request_id: &str, decision: &str, now: i64) {
        let Some(id) = self.waits.remove(request_id) else {
            return;
        };
        let Some(tool) = self.tools.get_mut(&id) else {
            return;
        };
        if !tool.waiting {
            return;
        }
        tool.waiting = false;
        if decision == "allowed" {
            tool.running = Some(now);
        } else {
            tool.done = true;
            self.after_tools(now);
        }
    }

    fn after_tools(&mut self, now: i64) {
        if self.tools.values().all(|tool| tool.done) {
            self.request_start = now;
            self.awaiting_output = true;
        }
    }

    fn finish(mut self, at: i64) -> Option<ad_core::TurnTiming> {
        self.close_reply();
        let mut spans: Vec<(i64, i64)> = Vec::new();
        for tool in self.tools.values_mut() {
            if let Some(start) = tool.running.take() {
                tool.spans.push((start, at));
            }
            spans.append(&mut tool.spans);
        }
        let tools_ms = union_ms(&mut spans);
        let ttft_ms = u64::try_from(self.ttft.max(0)).unwrap_or(0);
        let generation_ms = u64::try_from(self.generation.max(0)).unwrap_or(0);
        // ACP gives no request count or retry notice.
        if ttft_ms == 0 && generation_ms == 0 && tools_ms == 0 {
            return None;
        }
        Some(ad_core::TurnTiming {
            ttft_ms,
            generation_ms,
            tools_ms,
            retry_ms: 0,
            requests: 0,
            retries: 0,
        })
    }
}

/// The summed length of spans, overlapping ones counted once (tools run in parallel).
fn union_ms(spans: &mut Vec<(i64, i64)>) -> u64 {
    let mut spans: Vec<(i64, i64)> = spans.drain(..).filter(|(start, end)| end > start).collect();
    spans.sort_by_key(|(start, _)| *start);
    let mut total: i64 = 0;
    let mut current: Option<(i64, i64)> = None;
    for (start, end) in spans {
        match current {
            Some((current_start, current_end)) if start <= current_end => {
                current = Some((current_start, current_end.max(end)));
            }
            Some((current_start, current_end)) => {
                total += current_end - current_start;
                current = Some((start, end));
            }
            None => current = Some((start, end)),
        }
    }
    if let Some((start, end)) = current {
        total += end - start;
    }
    u64::try_from(total.max(0)).unwrap_or(0)
}

struct Entry {
    meta: Meta,
    turns: Vec<Value>,
    score: Score,
    session: Option<Session>,
    /// An agy still being started: a stop, removal or shutdown ends it before it is ready.
    starting: Option<Arc<Conn>>,
    /// Names the process whose messages count: a newer one replaces an older one's.
    generation: u64,
    /// The last turn sent: an idle close waits for the last one, not the first.
    last_run: u64,
    /// `session/load` replays the conversation, which the turns already hold.
    replaying: bool,
    run: Option<Run>,
    publish_scheduled: bool,
}

impl Entry {
    fn summary(&self) -> Value {
        let asking = self.run.as_ref().is_some_and(|run| !run.asks.is_empty());
        self.meta.summary(self.run.is_some(), asking)
    }

    /// Ends whatever agy the task has, open or still starting: what it sends from now on is
    /// not the task's. The caller kills what comes back, outside the lock.
    fn close(&mut self) -> Vec<Arc<Conn>> {
        self.generation += 1;
        let session = self.session.take().map(|session| session.conn);
        session.into_iter().chain(self.starting.take()).collect()
    }

    fn turn_items(&mut self) -> Option<&mut Vec<Value>> {
        let at = self.run.as_ref()?.turn;
        self.turns.get_mut(at)?["items"].as_array_mut()
    }
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    next_run: u64,
    next_generation: u64,
    closing: bool,
}

pub struct Runner {
    files: store::Files,
    options: Options,
    state: Mutex<State>,
    /// Keeps what the sink hears in the order it happened.
    order: Mutex<()>,
    this: Weak<Runner>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

fn new_turn(text: &str, images: &[Image]) -> Value {
    json!({
        "id": Uuid::new_v4().to_string(), "startedAt": now(), "endedAt": null,
        "status": "running", "stopReason": null, "error": null,
        "user": { "text": text, "images": images }, "items": [],
    })
}

/// The app's uploaded pictures that a task's messages hold.
fn uploaded_files(turns: &[Value]) -> Vec<String> {
    turns
        .iter()
        .filter_map(|turn| turn["user"]["images"].as_array())
        .flatten()
        .filter_map(|image| image["file"].as_str())
        .filter(|file| is_image_file(file))
        .map(str::to_string)
        .collect()
}

/// Model selection from ACP's config options or its older `models` extension.
fn reported_model(result: &Value) -> Option<&str> {
    result["configOptions"].as_array().and_then(|options| {
        options.iter().find(|option| option["category"] == "model" || option["id"] == "model")?["currentValue"].as_str()
    }).or_else(|| result.pointer("/models/currentModelId")?.as_str())
        .or_else(|| result["currentModelId"].as_str()).filter(|id| !id.is_empty())
}

/// ACP counts the whole prompt turn, not its separate model requests. AGY's headless output
/// includes reasoning in output; ACP may report it separately, so reconcile its stated total.
fn turn_usage(
    usage: &Value,
    model: Option<&str>,
    pricer: &dyn Pricer,
    at_ms: i64,
) -> Option<Value> {
    if !usage.is_object() {
        return None;
    }
    let field = |key: &str| usage[key].as_u64();
    let count = |key: &str| field(key).unwrap_or(0);
    let reasoning = count("thoughtTokens");
    let totals = || {
        let (input, output) = (field("inputTokens")?, field("outputTokens")?);
        let cache_read = count("cachedReadTokens");
        let cache_write = count("cachedWriteTokens");
        let sum = input.checked_add(output)?;
        let output = match field("totalTokens") {
            // Some ACP versions count the separately reported cache in totalTokens too.
            Some(total) => {
                let matches_total = |base: u64| {
                    base == total
                        || base
                            .checked_add(cache_read)
                            .and_then(|n| n.checked_add(cache_write))
                            == Some(total)
                };
                let included = reasoning <= output && matches_total(sum);
                let separate = sum.checked_add(reasoning).is_some_and(matches_total);
                match (included, separate) {
                    (true, false) => output,
                    (false, true) => output.checked_add(reasoning)?,
                    (true, true) if reasoning == 0 => output,
                    _ => return None,
                }
            }
            None if reasoning == 0 => output,
            _ => return None,
        };
        Some(Tokens {
            input,
            output,
            cache_read,
            cache_write,
            ..Tokens::default()
        })
    };
    let tokens = totals();
    let score = tokens.map_or(Score::UNKNOWN, |tokens| {
        agy_score(pricer, model, at_ms, tokens, true)
    });
    Some(json!({
        "requests": 1, "requestsExact": false, "input": count("inputTokens"),
        "output": tokens.map_or_else(|| count("outputTokens"), |tokens| tokens.output),
        "cacheRead": count("cachedReadTokens"), "cacheWrite": count("cachedWriteTokens"), "reasoning": reasoning,
        "cost": null, "models": [format!("agy/{}", model.unwrap_or("default"))], "score": score,
    }))
}

fn score_of(usage: &Value) -> Score {
    serde_json::from_value(usage["score"].clone()).unwrap_or(Score::UNKNOWN)
}

/// Whether a tool belongs to one of the app's own servers. AGY names an MCP tool
/// `mcp_<server>_<tool>`.
fn trusted(servers: &[String], name: &str) -> bool {
    servers.iter().any(|server| {
        let plain = server.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        name.starts_with(&format!("mcp_{server}_")) || name.starts_with(&format!("mcp_{plain}_"))
    })
}

/// The kinds of call (ACP's `ToolKind`) that are work on the user's machine or the web.
const WORK_KINDS: [&str; 7] = [
    "read", "edit", "delete", "move", "search", "execute", "fetch",
];

/// Whether a request only asks to let a call through: work, or an MCP tool, with one way to say
/// yes. AGY may ask other things the same way (its questions, a plan to review), which stay the
/// user's to answer, as does anything the app does not know.
fn only_a_permission(call: &Value, options: &Value) -> bool {
    let work = call["kind"]
        .as_str()
        .is_some_and(|kind| WORK_KINDS.contains(&kind))
        || call["name"]
            .as_str()
            .is_some_and(|name| name.starts_with("mcp_"));
    let yes = options.as_array().map_or(0, |options| {
        options
            .iter()
            .filter(|option| option["kind"] == "allow_once")
            .count()
    });
    work && yes == 1
}

impl Runner {
    /// Loads the saved tasks. Starts no process.
    pub fn open(options: Options) -> Arc<Runner> {
        let files = store::Files::new(&options.data_home);
        let mut entries = HashMap::new();
        for (mut meta, mut turns) in files.load_all() {
            // A turn that was running when the app ended did not finish.
            if let Some(turn) = turns.last_mut()
                && turn["status"] == "running"
            {
                turn["status"] = "error".into();
                turn["endedAt"] = now().into();
                turn["error"] = json!({ "message": "アプリが終了したため中断しました" });
                if let Some(items) = turn["items"].as_array_mut() {
                    items::cancel_all(items);
                }
                meta.status = "error".into();
                let _ = files.save(&meta, &turns);
            }
            // Older turns have no equivalent score; keep them as unpriced rather than applying
            // today's model choice or rates to an old conversation.
            let score = turns.iter().fold(Score::default(), |sum, turn| {
                sum.plus(score_of(&turn["usage"]))
            });
            let entry = Entry {
                meta,
                turns,
                score,
                session: None,
                generation: 0,
                replaying: false,
                run: None,
                publish_scheduled: false,
                starting: None,
                last_run: 0,
            };
            entries.insert(entry.meta.id.clone(), entry);
        }
        Arc::new_cyclic(|this| Runner {
            files,
            options,
            state: Mutex::new(State {
                entries,
                ..State::default()
            }),
            order: Mutex::new(()),
            this: this.clone(),
        })
    }

    fn arc(&self) -> Arc<Runner> {
        self.this.upgrade().expect("the runner is in use")
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn publish<R>(&self, work: impl FnOnce(&mut State, &mut Vec<Event>) -> R) -> R {
        let _order = lock(&self.order);
        let mut events = Vec::new();
        let result = work(&mut self.state(), &mut events);
        for event in events {
            (self.options.sink)(event);
        }
        result
    }

    fn save(&self, entry: &Entry) {
        if let Err(error) = self.files.save(&entry.meta, &entry.turns) {
            tracing::warn!("{error:#}");
        }
    }

    fn task_event(entry: &Entry, events: &mut Vec<Event>) {
        events.push(Event::Task(entry.summary()));
    }

    fn turn_event(entry: &Entry, events: &mut Vec<Event>) {
        let turn = entry
            .run
            .as_ref()
            .and_then(|run| entry.turns.get(run.turn))
            .or_else(|| entry.turns.last());
        if let Some(turn) = turn {
            events.push(Event::Turn {
                task_id: entry.meta.id.clone(),
                turn: turn.clone(),
            });
        }
    }

    // ------------------------------------------------------------- reading

    pub fn meta(&self, id: &str) -> Option<Meta> {
        self.state().entries.get(id).map(|entry| entry.meta.clone())
    }

    pub fn get(&self, id: &str) -> Option<Value> {
        self.state().entries.get(id).map(Entry::summary)
    }

    /// Every task with its summary, oldest first.
    pub fn list(&self) -> Vec<(Meta, Value)> {
        let state = self.state();
        let mut list: Vec<(Meta, Value)> = state
            .entries
            .values()
            .map(|entry| (entry.meta.clone(), entry.summary()))
            .collect();
        list.sort_by_key(|(meta, _)| meta.created_at);
        list
    }

    pub fn turns(&self, id: &str) -> anyhow::Result<Vec<Value>> {
        let state = self.state();
        Ok(state.entries.get(id).context(NOT_FOUND)?.turns.clone())
    }

    pub fn running(&self, id: &str) -> bool {
        self.state()
            .entries
            .get(id)
            .is_some_and(|entry| entry.run.is_some())
    }

    pub fn busy(&self) -> bool {
        self.state()
            .entries
            .values()
            .any(|entry| entry.run.is_some())
    }

    /// The last message of the last finished turn: what a leader said.
    pub fn last_answer(&self, id: &str) -> Option<String> {
        let state = self.state();
        let turn = state.entries.get(id)?.turns.last()?;
        let items = turn["items"].as_array()?;
        items
            .iter()
            .rev()
            .find(|item| item["type"] == "agent")
            .and_then(|item| item["text"].as_str())
            .map(str::to_string)
    }

    // ------------------------------------------------------------- tasks

    pub fn create(&self, new: NewTask) -> anyhow::Result<Value> {
        let mode = new.mode.unwrap_or_else(|| "default".into());
        if !MODES.contains(&mode.as_str()) {
            bail!("AGY のモードが不正です");
        }
        if !Path::new(&new.workspace).is_dir() {
            bail!("作業フォルダーが見つかりません");
        }
        let at = now();
        let meta = Meta {
            id: Uuid::new_v4().to_string(),
            title: NEW_TITLE.into(),
            workspace: new.workspace,
            model: new.model.filter(|model| !model.is_empty()),
            mode,
            instructions: new.instructions,
            mcp_servers: new.mcp_servers,
            custom: new.custom,
            session_id: None,
            status: "idle".into(),
            created_at: at,
            updated_at: at,
            archived: false,
            pinned: false,
            usage: None,
            team: new.team,
            extra: ad_core::handoff::Handoff::extra(new.handoff),
        };
        self.files.save(&meta, &[])?;
        Ok(self.publish(|state, events| {
            let entry = Entry {
                meta,
                turns: Vec::new(),
                score: Score::default(),
                session: None,
                generation: 0,
                replaying: false,
                run: None,
                publish_scheduled: false,
                starting: None,
                last_run: 0,
            };
            let summary = entry.summary();
            Self::task_event(&entry, events);
            state.entries.insert(entry.meta.id.clone(), entry);
            summary
        }))
    }

    /// Changes a task. A change of how agy runs it waits for the turn to end, and closes its
    /// agy so that the next message starts one with the change.
    pub async fn update(&self, id: &str, patch: Patch) -> anyhow::Result<Value> {
        if let Some(mode) = &patch.mode
            && !MODES.contains(&mode.as_str())
        {
            bail!("AGY のモードが不正です");
        }
        let (summary, closed) = self.publish(|state, events| {
            let entry = state.entries.get_mut(id).context(NOT_FOUND)?;
            let model = patch
                .model
                .clone()
                .map(|model| (!model.is_empty()).then_some(model));
            let reconfigures = model
                .as_ref()
                .is_some_and(|model| *model != entry.meta.model)
                || patch
                    .mode
                    .as_ref()
                    .is_some_and(|mode| *mode != entry.meta.mode)
                || patch
                    .instructions
                    .as_ref()
                    .is_some_and(|text| *text != entry.meta.instructions)
                || patch
                    .mcp_servers
                    .as_ref()
                    .is_some_and(|servers| *servers != entry.meta.mcp_servers)
                || patch
                    .custom
                    .as_ref()
                    .is_some_and(|custom| *custom != entry.meta.custom);
            if reconfigures && entry.run.is_some() {
                return Err(anyhow::Error::new(Busy));
            }
            if let Some(title) = &patch.title {
                let title = title.trim();
                if title.is_empty() {
                    bail!("タイトルが空です");
                }
                entry.meta.title = clip(title, 120);
            }
            if let Some(archived) = patch.archived {
                entry.meta.archived = archived;
            }
            if let Some(pinned) = patch.pinned {
                entry.meta.pinned = pinned;
            }
            if let Some(model) = model {
                entry.meta.model = model;
            }
            if let Some(mode) = &patch.mode {
                entry.meta.mode = mode.clone();
            }
            if let Some(text) = &patch.instructions {
                entry.meta.instructions = text.clone();
            }
            if let Some(servers) = &patch.mcp_servers {
                entry.meta.mcp_servers = servers.clone();
            }
            if let Some(custom) = &patch.custom {
                entry.meta.custom = custom.clone();
            }
            entry.meta.updated_at = now();
            let closed = if reconfigures {
                entry.close()
            } else {
                Vec::new()
            };
            self.save(entry);
            Self::task_event(entry, events);
            Ok((entry.summary(), closed))
        })?;
        for conn in closed {
            conn.kill().await;
        }
        Ok(summary)
    }

    pub async fn remove(&self, id: &str) -> anyhow::Result<()> {
        if self.running(id) {
            self.stop(id).await?;
        }
        let (closed, pictures) = self.publish(|state, events| {
            let mut entry = state.entries.remove(id).context(NOT_FOUND)?;
            events.push(Event::Removed(id.to_string()));
            anyhow::Ok((entry.close(), uploaded_files(&entry.turns)))
        })?;
        for conn in closed {
            conn.kill().await;
        }
        self.files.delete(id)?;
        // Only once the record is gone: while it stays, a restart would load the task with its
        // pictures.
        for file in pictures {
            if let Err(error) = std::fs::remove_file(self.options.attachments.join(&file))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!("cannot delete the uploaded picture {file}: {error}");
            }
        }
        Ok(())
    }

    /// Stops every turn and closes every agy.
    pub async fn shutdown(&self) {
        let ids: Vec<String> = {
            let mut state = self.state();
            state.closing = true;
            state.entries.keys().cloned().collect()
        };
        // At once: each stop may wait for an agy that does not answer.
        let mut stops = tokio::task::JoinSet::new();
        for id in ids.into_iter().filter(|id| self.running(id)) {
            let runner = self.arc();
            stops.spawn(async move {
                let _ = runner.stop(&id).await;
            });
        }
        while stops.join_next().await.is_some() {}
        let closed: Vec<Arc<Conn>> = {
            let mut state = self.state();
            state.entries.values_mut().flat_map(Entry::close).collect()
        };
        for conn in closed {
            conn.kill().await;
        }
    }

    // ------------------------------------------------------------- turns

    /// Refuse permission requests for this turn, without changing the session mode.
    pub fn request_handoff(&self, id: &str, text: &str) -> anyhow::Result<()> {
        self.start_turn(id, text, Vec::new(), "", true)
    }

    /// Starts a turn. `context` goes to AGY before `text` but is not shown as the user's
    /// message. Returns once the turn is taken; what happens next comes as events.
    pub fn send(
        &self,
        id: &str,
        text: &str,
        images: Vec<Image>,
        context: &str,
    ) -> anyhow::Result<()> {
        self.start_turn(id, text, images, context, false)
    }

    fn start_turn(
        &self,
        id: &str,
        text: &str,
        images: Vec<Image>,
        context: &str,
        handoff: bool,
    ) -> anyhow::Result<()> {
        if text.trim().is_empty() && images.is_empty() {
            bail!("メッセージが空です");
        }
        let mut prompt = Vec::new();
        let run = self.publish(|state, events| {
            if state.closing {
                bail!("アプリを終了しています");
            }
            state.next_run += 1;
            let run = state.next_run;
            let entry = state.entries.get_mut(id).context(NOT_FOUND)?;
            if entry.run.is_some() {
                return Err(anyhow::Error::new(Busy));
            }
            if let Some(note) =
                ad_core::handoff::Handoff::first_context(&entry.meta.extra, &entry.turns)
            {
                prompt.push(json!({ "type": "text", "text": note }));
            }
            entry.turns.push(new_turn(text, &images));
            entry.last_run = run;
            entry.meta.status = "running".into();
            let at = now();
            entry.meta.updated_at = at;
            if entry.meta.title == NEW_TITLE {
                let line = text.trim().lines().next().unwrap_or("").trim_end();
                entry.meta.title = clip(
                    if line.is_empty() {
                        "画像付きタスク"
                    } else {
                        line
                    },
                    120,
                );
            }
            let (done, _) = watch::channel(false);
            entry.run = Some(Run {
                run,
                handoff,
                turn: entry.turns.len() - 1,
                stopping: false,
                asks: HashMap::new(),
                done,
                timing: AcpTiming::new(at),
            });
            self.save(entry);
            Self::task_event(entry, events);
            Self::turn_event(entry, events);
            Ok(run)
        })?;
        if !context.trim().is_empty() {
            prompt.push(json!({ "type": "text", "text": context }));
        }
        if !text.trim().is_empty() {
            prompt.push(json!({ "type": "text", "text": text }));
        }
        let (runner, task) = (self.arc(), id.to_string());
        tokio::spawn(async move { runner.execute(task, run, prompt, images).await });
        Ok(())
    }

    async fn execute(
        self: Arc<Self>,
        id: String,
        run: u64,
        mut prompt: Vec<Value>,
        images: Vec<Image>,
    ) {
        let outcome: anyhow::Result<(Value, Option<String>)> = async {
            for image in &images {
                let bytes = tokio::fs::read(self.options.attachments.join(&image.file))
                    .await
                    .context("添付画像を読めませんでした")?;
                let data = base64::engine::general_purpose::STANDARD.encode(bytes);
                prompt.push(json!({ "type": "image", "mimeType": image.mime_type, "data": data }));
            }
            let session = self.session(&id, run).await?;
            if self.stopping(&id, run) {
                bail!("停止しました");
            }
            let params = json!({ "sessionId": session.id, "prompt": prompt });
            let result = session.conn.request("session/prompt", params, None).await?;
            // ACP has no separate start acknowledgement. Even a cancelled result is
            // a response to the prompt, unlike a failure to open or send it.
            if let Some(entry) = self.state().entries.get_mut(&id)
                && entry.run.as_ref().is_some_and(|live| live.run == run)
            {
                ad_core::handoff::Handoff::accepted(&mut entry.meta.extra);
            }
            let model = self
                .state()
                .entries
                .get(&id)
                .and_then(|entry| entry.session.as_ref())
                .filter(|current| current.model == session.model)
                .and_then(|current| current.model.clone());
            Ok((result, model))
        }
        .await;
        let stopping = self.stopping(&id, run);
        let (status, error, usage) = match outcome {
            Ok((result, model)) => {
                let usage = turn_usage(
                    &result["usage"],
                    model.as_deref(),
                    self.options.pricer.as_ref(),
                    now(),
                );
                match result["stopReason"].as_str().unwrap_or("end_turn") {
                    "cancelled" => (Status::Stopped, None, usage),
                    "refusal" => (
                        Status::Error,
                        Some("AGY が応答を断りました".to_string()),
                        usage,
                    ),
                    _ if stopping => (Status::Stopped, None, usage),
                    _ => (Status::Done, None, usage),
                }
            }
            Err(_) if stopping => (Status::Stopped, None, None),
            Err(error) => (Status::Error, Some(format!("{error:#}")), None),
        };
        self.finish(&id, run, status, error, usage);
    }

    fn stopping(&self, id: &str, run: u64) -> bool {
        let state = self.state();
        let live = state.entries.get(id).and_then(|entry| entry.run.as_ref());
        live.is_none_or(|live| live.run != run || live.stopping)
    }

    /// The task's agy and session, started when there is none.
    async fn session(&self, id: &str, run: u64) -> anyhow::Result<Session> {
        // Asked before every turn, also on an agy that is open: AI credits may have been turned
        // on since it started, and the turn would spend them.
        let (program, env) = match (self.options.launch)() {
            Ok(found) => found,
            Err(error) => {
                let closed = {
                    let mut state = self.state();
                    let entry = state.entries.get_mut(id);
                    entry.map(Entry::close).unwrap_or_default()
                };
                for conn in closed {
                    conn.kill().await;
                }
                return Err(error);
            }
        };
        let (meta, generation) = {
            let mut state = self.state();
            state.next_generation += 1;
            let generation = state.next_generation;
            let entry = state.entries.get_mut(id).context(NOT_FOUND)?;
            if let Some(session) = &entry.session {
                return Ok(session.clone());
            }
            entry.generation = generation;
            (entry.meta.clone(), generation)
        };
        let mut instructions = (self.options.instructions)(&meta);
        if !meta.instructions.trim().is_empty() {
            if !instructions.is_empty() {
                instructions.push_str("\n\n");
            }
            instructions.push_str(&meta.instructions);
        }
        let mut args = vec!["acp".to_string()];
        if meta.mode == FULL_ACCESS {
            args.push("--dangerously-skip-permissions".into());
        }
        let command = launch::Command { program, args };
        let (conn, incoming) = Conn::spawn(command, Path::new(&meta.workspace), env)?;
        tokio::spawn(
            self.arc()
                .dispatch(id.to_string(), generation, conn.clone(), incoming),
        );
        let held = {
            let mut state = self.state();
            let entry = state.entries.get_mut(id);
            entry.is_some_and(|entry| {
                let live = entry
                    .run
                    .as_ref()
                    .is_some_and(|live| live.run == run && !live.stopping);
                if live && entry.generation == generation {
                    entry.starting = Some(conn.clone());
                }
                live && entry.generation == generation
            })
        };
        if !held {
            conn.kill().await;
            bail!("停止しました");
        }
        let started = self.open_session(id, &conn, &meta, &instructions).await;
        let (session, notice) = match started {
            Ok(started) => started,
            Err(error) => {
                {
                    let mut state = self.state();
                    if let Some(entry) = state.entries.get_mut(id)
                        && entry.generation == generation
                    {
                        entry.starting = None;
                    }
                }
                conn.kill().await;
                return Err(error);
            }
        };
        let kept = self.publish(|state, events| {
            let Some(entry) = state.entries.get_mut(id) else {
                return false;
            };
            if entry.generation != generation {
                return false;
            }
            entry.starting = None;
            entry.session = Some(session.clone());
            entry.meta.session_id = Some(session.id.clone());
            if let Some(notice) = notice
                && entry.run.as_ref().is_some_and(|live| live.run == run)
                && let Some(items) = entry.turn_items()
            {
                items.push(items::notice(&notice));
                Self::turn_event(entry, events);
            }
            self.save(entry);
            true
        });
        if !kept {
            conn.kill().await;
            bail!("AGY の設定が変わりました。もう一度送ってください。");
        }
        Ok(session)
    }

    /// Initializes agy and opens the task's session: the saved one when agy still has it.
    async fn open_session(
        &self,
        id: &str,
        conn: &Arc<Conn>,
        meta: &Meta,
        instructions: &str,
    ) -> anyhow::Result<(Session, Option<String>)> {
        let limit = Some(self.options.request_timeout);
        let init = conn
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
                    "clientInfo": { "name": "agent-planet", "version": env!("CARGO_PKG_VERSION") },
                }),
                limit,
            )
            .await
            .context("agy acp を初期化できませんでした")?;
        let mut base = json!({ "cwd": meta.workspace, "mcpServers": meta.mcp_servers });
        if !instructions.is_empty() {
            base["_meta"] =
                json!({ "antigravity": { "systemPrompt": { "append": instructions } } });
        }
        let capabilities = &init["agentCapabilities"];
        let mut notice = None;
        let mut resumed = None;
        if let Some(saved) = &meta.session_id {
            let mut params = base.clone();
            params["sessionId"] = saved.clone().into();
            let mut attempt = Err(anyhow::anyhow!("agy は会話の再開に対応していません"));
            if capabilities["sessionCapabilities"]["resume"].is_object() {
                attempt = conn.request("session/resume", params.clone(), limit).await;
            }
            // Loading replays the whole conversation, so it is the second choice only.
            if let Err(error) = &attempt
                && capabilities["loadSession"] == true
            {
                tracing::debug!("an AGY session did not resume, loading it: {error:#}");
                self.set_replaying(id, true);
                attempt = conn.request("session/load", params, limit).await;
                self.set_replaying(id, false);
            }
            match attempt {
                Ok(result) => {
                    resumed = Some((saved.clone(), reported_model(&result).map(str::to_string)))
                }
                Err(error) => {
                    tracing::warn!("an AGY session did not resume: {error:#}");
                    notice = Some(
                        "AGY が前の会話を開けなかったため、新しい会話で続けます。".to_string(),
                    );
                }
            }
        }
        let (session, mut model) = match resumed {
            Some(session) => session,
            None => {
                let created = conn.request("session/new", base, limit).await?;
                let id = created["sessionId"]
                    .as_str()
                    .context("agy が会話の ID を返しませんでした")?
                    .to_string();
                (id, reported_model(&created).map(str::to_string))
            }
        };
        if let Some(selected) = &meta.model {
            let result = conn
                .request(
                    "session/set_model",
                    json!({ "sessionId": session, "modelId": selected }),
                    limit,
                )
                .await
                .with_context(|| format!("AGY のモデル「{selected}」を選べませんでした"))?;
            model = Some(reported_model(&result).unwrap_or(selected).to_string());
        }
        if meta.mode != "default" {
            // Full access is `default` with the flag agy was started with. Said all the same, so
            // that a resumed conversation keeps no mode it had before.
            let mode = match meta.mode.as_str() {
                FULL_ACCESS => "default",
                mode => mode,
            };
            conn.request(
                "session/set_mode",
                json!({ "sessionId": session, "modeId": mode }),
                limit,
            )
            .await
            .context("AGY のモードを選べませんでした")?;
        }
        Ok((
            Session {
                conn: conn.clone(),
                id: session,
                model,
            },
            notice,
        ))
    }

    fn set_replaying(&self, id: &str, replaying: bool) {
        if let Some(entry) = self.state().entries.get_mut(id) {
            entry.replaying = replaying;
        }
    }

    /// What one agy process says, in order.
    async fn dispatch(
        self: Arc<Self>,
        id: String,
        generation: u64,
        conn: Arc<Conn>,
        mut incoming: mpsc::UnboundedReceiver<Incoming>,
    ) {
        while let Some(message) = incoming.recv().await {
            match message {
                Incoming::Notification { method, params } if method == "session/update" => {
                    self.on_update(&id, generation, &params["update"]);
                }
                Incoming::Notification { .. } => {}
                Incoming::Request {
                    id: asked,
                    method,
                    params,
                } if method == "session/request_permission" => {
                    self.on_permission(&id, generation, &conn, asked, &params);
                }
                // The app offers agy no files or terminals of its own: agy uses its own.
                Incoming::Request { id: asked, .. } => conn.refuse(&asked, -32601, "not supported"),
                Incoming::Answer { id: asked, answer } => conn.settle(asked, answer),
                Incoming::Closed(_) => {
                    conn.close_pending();
                    let mut state = self.state();
                    if let Some(entry) = state.entries.get_mut(&id)
                        && entry.generation == generation
                    {
                        entry.session = None;
                    }
                    break;
                }
            }
        }
    }

    fn on_update(&self, id: &str, generation: u64, update: &Value) {
        let mut context_moved = false;
        let schedule = {
            let mut state = self.state();
            let Some(entry) = state.entries.get_mut(id) else {
                return;
            };
            if entry.generation != generation || entry.replaying {
                return;
            }
            if matches!(
                update["sessionUpdate"].as_str(),
                Some("config_option_update" | "current_model_update")
            ) && let Some(model) = reported_model(update)
                && let Some(session) = &mut entry.session
            {
                session.model = Some(model.to_string());
            }
            if update["sessionUpdate"] == "usage_update" {
                let usage = json!({ "used": update["used"], "size": update["size"] });
                context_moved = entry.meta.usage.as_ref() != Some(&usage);
                entry.meta.usage = Some(usage);
            }
            let at = now();
            if let Some(run) = entry.run.as_mut() {
                run.timing.on_update(update, at);
            }
            let changed = entry
                .turn_items()
                .is_some_and(|items| items::apply(items, update, at));
            if changed && ad_core::handoff::Handoff::accepted(&mut entry.meta.extra) {
                self.save(entry);
            }
            let schedule = changed && !entry.publish_scheduled;
            if schedule {
                entry.publish_scheduled = true;
            }
            schedule
        };
        // The ring is on the task, not the turn: it moves while the turn works.
        if context_moved {
            self.publish(|state, events| {
                if let Some(entry) = state.entries.get(id) {
                    Self::task_event(entry, events);
                }
            });
        }
        if schedule {
            let (runner, task) = (self.arc(), id.to_string());
            tokio::spawn(async move {
                tokio::time::sleep(PUBLISH_DELAY).await;
                runner.publish(|state, events| {
                    if let Some(entry) = state.entries.get_mut(&task) {
                        entry.publish_scheduled = false;
                        Self::turn_event(entry, events);
                    }
                });
            });
        }
    }

    fn on_permission(&self, id: &str, generation: u64, conn: &Conn, asked: Value, params: &Value) {
        let call = &params["toolCall"];
        let options = &params["options"];
        // AGY names an MCP tool `mcp_<server>_<tool>` in `name`; the title is free text.
        let name = call["name"].as_str().unwrap_or("");
        let (given, full_access) = {
            let mut state = self.state();
            let Some(entry) = state.entries.get_mut(id).filter(|entry| {
                entry.generation == generation
                    && !entry.replaying
                    && entry
                        .run
                        .as_ref()
                        .is_some_and(|run| !run.stopping && !run.handoff)
            }) else {
                drop(state);
                conn.answer(&asked, json!({ "outcome": { "outcome": "cancelled" } }));
                return;
            };
            if ad_core::handoff::Handoff::accepted(&mut entry.meta.extra) {
                self.save(entry);
            }
            // Only a server this task was given: a server of the user's own AGY setup may share
            // the name.
            let given: Vec<String> = entry
                .meta
                .mcp_servers
                .iter()
                .filter_map(|server| server["name"].as_str())
                .filter(|server| self.options.trusted_mcp.iter().any(|own| own == server))
                .map(str::to_string)
                .collect();
            (given, entry.meta.mode == FULL_ACCESS)
        };
        // agy's flag does not promise to silence everything that can ask (a hook of the user's
        // setup may still say `ask`), so a full-access task allows what is left itself.
        if (trusted(&given, name) || (full_access && only_a_permission(call, options)))
            && let Some(allow) = options
                .as_array()
                .and_then(|options| options.iter().find(|option| option["kind"] == "allow_once"))
        {
            let chosen =
                json!({ "outcome": { "outcome": "selected", "optionId": allow["optionId"] } });
            conn.answer(&asked, chosen);
            return;
        }
        let taken = self.publish(|state, events| {
            let Some(entry) = state.entries.get_mut(id) else {
                return false;
            };
            if entry.generation != generation || entry.run.as_ref().is_none_or(|run| run.stopping) {
                return false;
            }
            let request_id = format!("agy-{}", Uuid::new_v4());
            let at = now();
            let Some(items) = entry.turn_items() else {
                return false;
            };
            items::ask(items, call, &request_id, options, at);
            if let Some(run) = entry.run.as_mut() {
                run.timing.ask(call, &request_id, at);
                run.asks.insert(request_id, asked.clone());
            }
            self.save(entry);
            events.push(Event::Approval {
                task_id: id.to_string(),
            });
            Self::task_event(entry, events);
            Self::turn_event(entry, events);
            true
        });
        if !taken {
            conn.answer(&asked, json!({ "outcome": { "outcome": "cancelled" } }));
        }
    }

    /// The user's answer to a question of AGY's; `None` cancels it. Whether the question was
    /// one of the AGY tasks'.
    pub fn respond(&self, request_id: &str, option_id: Option<&str>) -> anyhow::Result<bool> {
        let answer = self.publish(|state, events| {
            for entry in state.entries.values_mut() {
                let Some(asked) = entry
                    .run
                    .as_ref()
                    .and_then(|run| run.asks.get(request_id).cloned())
                else {
                    continue;
                };
                let items = entry.turn_items().context(NOT_FOUND)?;
                let (decision, result) = match option_id {
                    Some(option) => {
                        let kind = items::option_kind(items, request_id, option)
                            .context("この選択肢はありません")?;
                        let decision = if kind.starts_with("allow") {
                            "allowed"
                        } else {
                            "rejected"
                        };
                        (
                            decision,
                            json!({ "outcome": { "outcome": "selected", "optionId": option } }),
                        )
                    }
                    None => (
                        "cancelled",
                        json!({ "outcome": { "outcome": "cancelled" } }),
                    ),
                };
                let at = now();
                items::answered(items, request_id, decision);
                if let Some(run) = entry.run.as_mut() {
                    run.timing.answered(request_id, decision, at);
                    run.asks.remove(request_id);
                }
                let conn = entry.session.as_ref().map(|session| session.conn.clone());
                self.save(entry);
                Self::task_event(entry, events);
                Self::turn_event(entry, events);
                return Ok(Some((conn, asked, result)));
            }
            anyhow::Ok(None)
        })?;
        match answer {
            Some((conn, asked, result)) => {
                if let Some(conn) = conn {
                    conn.answer(&asked, result);
                }
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Stops a task's turn: AGY is asked to cancel, and its agy is closed when it does not.
    /// Returns the task's summary.
    pub async fn stop(&self, id: &str) -> anyhow::Result<Option<Value>> {
        let stopping = self.publish(|state, events| {
            let entry = state.entries.get_mut(id).context(NOT_FOUND)?;
            let Some(run) = entry.run.as_mut() else {
                return Ok(None);
            };
            run.stopping = true;
            let (run_id, done) = (run.run, run.done.subscribe());
            let asks: Vec<(String, Value)> = run.asks.drain().collect();
            let at = now();
            for (request, _) in &asks {
                run.timing.answered(request, "cancelled", at);
            }
            if let Some(items) = entry.turn_items() {
                for (request, _) in &asks {
                    items::answered(items, request, "cancelled");
                }
            }
            let session = entry
                .session
                .as_ref()
                .map(|session| (session.conn.clone(), session.id.clone()));
            // An agy still starting has nothing to cancel: it goes.
            let starting = if session.is_none() {
                entry.close()
            } else {
                Vec::new()
            };
            Self::task_event(entry, events);
            Self::turn_event(entry, events);
            anyhow::Ok(Some((run_id, done, session, asks, starting)))
        })?;
        let Some((run, mut done, session, asks, starting)) = stopping else {
            return Ok(self.get(id));
        };
        for conn in starting {
            conn.kill().await;
        }
        if let Some((conn, session)) = &session {
            for (_, asked) in asks {
                conn.answer(&asked, json!({ "outcome": { "outcome": "cancelled" } }));
            }
            let _ = conn.notify("session/cancel", json!({ "sessionId": session }));
        }
        let limit = self.options.stop_timeout;
        if tokio::time::timeout(limit, done.wait_for(|done| *done))
            .await
            .is_err()
        {
            // AGY did not stop: its process goes, and the turn ends here.
            let closed = {
                let mut state = self.state();
                let entry = state.entries.get_mut(id);
                entry.map(Entry::close).unwrap_or_default()
            };
            for conn in closed {
                conn.kill().await;
            }
            self.finish(id, run, Status::Stopped, None, None);
        }
        Ok(self.get(id))
    }

    fn finish(
        &self,
        id: &str,
        run: u64,
        status: Status,
        error: Option<String>,
        usage: Option<Value>,
    ) {
        let idle = self.publish(|state, events| {
            let entry = state.entries.get_mut(id)?;
            if entry.run.as_ref().is_none_or(|live| live.run != run) {
                return None;
            }
            let live = entry.run.take()?;
            let at = now();
            if let Some(turn) = entry.turns.get_mut(live.turn) {
                if let Some(items) = turn["items"].as_array_mut() {
                    items::cancel_all(items);
                }
                turn["endedAt"] = at.into();
                turn["status"] = match status {
                    Status::Done => "done",
                    Status::Stopped => "cancelled",
                    Status::Error => "error",
                }
                .into();
                if let Some(message) = &error {
                    turn["error"] = json!({ "message": message });
                }
                if let Some(usage) = usage {
                    turn["usage"] = usage;
                }
                if let Some(timing) = live.timing.finish(at) {
                    turn["timing"] = json!(timing);
                }
                entry.score = entry.score.plus(score_of(&turn["usage"]));
                turn["totalScore"] = json!(entry.score);
            }
            entry.meta.status = status.name().into();
            entry.meta.updated_at = now();
            let _ = live.done.send(true);
            self.save(entry);
            Self::task_event(entry, events);
            if let Some(turn) = entry.turns.get(live.turn) {
                events.push(Event::Turn {
                    task_id: id.to_string(),
                    turn: turn.clone(),
                });
            }
            events.push(Event::Finished {
                task_id: id.to_string(),
                status: status.name(),
                error: error.clone(),
            });
            Some(entry.generation)
        });
        if let Some(generation) = idle {
            self.close_when_idle(id, generation, run);
        }
    }

    /// Closes the task's agy when nothing used it for a while.
    fn close_when_idle(&self, id: &str, generation: u64, run: u64) {
        let (runner, task) = (self.this.clone(), id.to_string());
        let idle = self.options.idle;
        tokio::spawn(async move {
            tokio::time::sleep(idle).await;
            let Some(runner) = runner.upgrade() else {
                return;
            };
            let closed = {
                let mut state = runner.state();
                state.entries.get_mut(&task).and_then(|entry| {
                    let unused = entry.run.is_none() && entry.last_run == run;
                    (unused && entry.generation == generation)
                        .then(|| entry.session.take())
                        .flatten()
                })
            };
            if let Some(session) = closed {
                session.conn.kill().await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_access_answers_permissions_but_not_questions() {
        let call = |name: &str, kind: &str| json!({ "name": name, "kind": kind });
        let option = |kind: &str| json!({ "optionId": kind, "kind": kind });
        let permission = json!([
            option("allow_once"),
            option("allow_always"),
            option("reject_once")
        ]);
        for work in [
            call("edit_file", "edit"),
            call("read_file", "read"),
            call("run_command", "execute"),
            call("mcp_other_tool", "other"),
        ] {
            assert!(only_a_permission(&work, &permission), "{work}");
        }
        // A plan to review, and anything of a kind the app does not know.
        assert!(!only_a_permission(
            &call("exit_plan", "switch_mode"),
            &permission
        ));
        assert!(!only_a_permission(
            &call("ask_question", "other"),
            &permission
        ));
        // Several ways to say yes are a choice, which is the user's to make.
        let choice = json!([option("allow_once"), option("allow_once")]);
        assert!(!only_a_permission(&call("edit_file", "edit"), &choice));
    }

    #[test]
    fn only_the_apps_own_servers_are_trusted() {
        let servers = vec!["agent-team".to_string()];
        assert!(trusted(&servers, "mcp_agent-team_spawn_child"));
        assert!(trusted(&servers, "mcp_agent_team_spawn_child"));
        assert!(!trusted(&servers, "mcp_other_tool"));
        assert!(!trusted(&servers, "run_command"));
    }

    #[test]
    fn only_the_uploads_a_task_holds_are_its_to_delete() {
        let id = "0a1b2c3d-0000-4000-8000-000000000001";
        for good in [format!("{id}.png"), format!("{id}.webp")] {
            assert!(is_image_file(&good), "{good}");
        }
        for bad in [
            "../outside.png",
            "..\\outside.png",
            "a/b.png",
            "C:x.png",
            "shot.png",
            "x.exe",
            ".png",
        ] {
            assert!(!is_image_file(bad), "{bad}");
        }
        let turns = vec![
            json!({ "user": { "images": [{ "file": format!("{id}.png") }, { "file": "../x.png" }] } }),
            json!({ "user": { "images": [{ "file": format!("{id}.jpg") }] }, "items": [] }),
        ];
        assert_eq!(
            uploaded_files(&turns),
            [format!("{id}.png"), format!("{id}.jpg")]
        );
    }

    #[test]
    fn acp_prices_reasoning_once_and_skips_ambiguous_or_tiered_totals() {
        use crate::usage::{Rates, Tier, USD_PER_POINT};
        struct Price;
        impl Pricer for Price {
            fn rates(&self, _: &str) -> Option<Rates> {
                None
            }
            fn agy_rates(&self, _: &str, _: i64) -> Option<Rates> {
                let base = Rates {
                    input: Some(3.0),
                    output: Some(15.0),
                    cache_read: Some(0.15),
                    ..Rates::default()
                };
                Some(Rates {
                    tiers: vec![Tier {
                        input_tokens_above: 200_000,
                        rates: base.clone(),
                    }],
                    ..base
                })
            }
        }
        let usage = |input, read, total| {
            turn_usage(&json!({ "inputTokens": input, "outputTokens": 20, "cachedReadTokens": read, "thoughtTokens": 5, "totalTokens": total }), Some("test"), &Price, 0).unwrap()
        };
        for (total, output) in [(120, 20), (125, 25), (170, 20), (175, 25)] {
            let result = usage(100, 50, total);
            let dollars = (100.0 * 3.0 + 50.0 * 0.15 + output as f64 * 15.0) / 1_000_000.0;
            assert_eq!(result["output"], output);
            assert!(
                (result["score"]["points"].as_f64().unwrap() * USD_PER_POINT - dollars).abs()
                    < 1e-9
            );
        }
        assert_eq!(usage(100, 5, 125)["score"]["unpriced"], 1);
        assert_eq!(usage(200_000, 50, 200_020)["score"]["unpriced"], 1);
    }

    #[test]
    fn agys_usage_is_counted_without_a_price() {
        let usage = turn_usage(
            &json!({ "inputTokens": 10, "outputTokens": 2, "cachedReadTokens": 5, "thoughtTokens": 1, "totalTokens": 12 }),
            Some("gemini-x"), &crate::usage::NoPrices, 0,
        )
        .unwrap();
        assert_eq!(usage["models"], json!(["agy/gemini-x"]));
        assert_eq!(usage["input"], 10);
        assert_eq!(usage["cacheRead"], 5);
        assert_eq!(usage["reasoning"], 1);
        assert!(usage["cost"].is_null());
        assert_eq!(usage["score"]["unpriced"], 1);
        assert_eq!(usage["requestsExact"], false);
        assert!(turn_usage(&Value::Null, None, &crate::usage::NoPrices, 0).is_none());
    }

    #[test]
    fn acp_timing_leaves_out_approval_waits_and_merges_parallel_tools() {
        let mut timing = AcpTiming::new(1_000);
        let chunk = |kind: &str, text: &str| json!({ "sessionUpdate": kind, "content": { "type": "text", "text": text } });
        let call = |id: &str, status: &str| json!({ "sessionUpdate": "tool_call", "toolCallId": id, "status": status });
        let update = |id: &str, status: &str| json!({ "sessionUpdate": "tool_call_update", "toolCallId": id, "status": status });
        // A reply streams from 1.2s to 1.5s: ttft 200ms, generation 300ms.
        timing.on_update(&chunk("agent_message_chunk", "hi"), 1_200);
        timing.on_update(&chunk("agent_thought_chunk", "hmm"), 1_500);
        // Two calls start (2.0s, 2.1s); a waits for approval from 2.2s to 3.2s.
        timing.on_update(&call("a", "pending"), 2_000);
        timing.on_update(&call("b", "in_progress"), 2_100);
        timing.ask(
            &json!({ "toolCallId": "a", "name": "run_command" }),
            "r1",
            2_200,
        );
        timing.answered("r1", "allowed", 3_200);
        timing.on_update(&update("b", "completed"), 3_000);
        timing.on_update(&update("a", "completed"), 3_700);
        // The next reply waits from the last tool's end (3.7s) to its first chunk (4.0s).
        timing.on_update(&chunk("agent_message_chunk", "ok"), 4_000);
        timing.on_update(&chunk("agent_message_chunk", "!"), 4_300);
        assert_eq!(
            timing.finish(5_000),
            Some(ad_core::TurnTiming {
                // 3.7s -> 4.0s plus the first wait 1.0s -> 1.2s.
                ttft_ms: 500,
                // 1.2s -> 1.5s and 4.0s -> 4.3s.
                generation_ms: 600,
                // a: 2.0s..2.2s + 3.2s..3.7s; b: 2.1s..3.0s; union 2.0s..3.0s + 3.2s..3.7s.
                tools_ms: 1_500,
                retry_ms: 0,
                requests: 0,
                retries: 0,
            })
        );
    }

    #[test]
    fn a_turn_with_nothing_measured_has_no_timing() {
        let timing = AcpTiming::new(1_000);
        assert_eq!(timing.finish(1_000), None);
    }
}
