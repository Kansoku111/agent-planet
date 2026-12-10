//! Claude Code tasks ("CL"): each runs the user's own `claude` in a pseudo
//! terminal on this PC (the old server/terminals.js). The server keeps a copy
//! of each screen, so a window that opens a task later (or reconnects) first
//! gets the current screen, then the live output. Hooks passed with
//! `--settings` tell the session (to resume it after a restart) and whether
//! Claude is working, waiting for an approval, or done.
//!
//! All state sits behind one lock that is never held across an `await`.
//! Events and frames for windows are only queued by [`Host`] and
//! [`Viewer`], so they are sent under the lock and keep their order.

mod fallback;
mod io;
mod lifecycle;
mod prompts;
mod reports;
mod send;

#[cfg(test)]
mod tests;

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::AbortHandle;

use crate::hooks::{Activity, Background, BackgroundWork};
use crate::launch::{self, Env};
use crate::pty::{PtyProcess, PtySpawner};
use crate::screen::{Mirror, Size};
use crate::store::{self, Defaults, Record, Saver};
use crate::transcript::{Snapshot, Transcripts};
use crate::usage::{Pricer, Score};
use crate::watch::{CHECK_EVERY, Watchers};

pub use fallback::LimitedTurn;
pub use lifecycle::{Cleared, NOT_CLEARED, NewTask, SwitchTarget, check_choice};
pub use prompts::{Answer, Dialog, QuestionTicket, Reply};

/// The waits of the old app. Tests shorten them.
#[derive(Debug, Clone)]
pub struct Timing {
    /// How long a start with a prompt counts as working before its turn is
    /// seen.
    pub prompt_start_limit: Duration,
    /// A typed message: the pause before Enter (longer for long text, up to the
    /// cap), and the Enter retries while Claude Code stays idle.
    pub send_enter: Duration,
    pub send_enter_max: Duration,
    pub send_retry: Duration,
    pub send_retries: u32,
    /// Claude Code takes a pasted message this long after it reports its
    /// session, or this long after the start when it never does.
    pub ready_poll: Duration,
    pub ready_delay: Duration,
    pub ready_fallback: Duration,
    /// How long after a resize the screen is redrawn (resizes come in bursts
    /// while a window is dragged).
    pub redraw_delay: Duration,
    /// How long a Stop hook has to arrive after Claude Code says it is idle.
    pub idle_grace: Duration,
    /// How often the end of a turn is looked for after an Esc: quickly the
    /// first 16 times, then slowly.
    pub esc_fast: Duration,
    pub esc_slow: Duration,
    /// How long a restart waits for Claude Code to leave.
    pub exit_wait: Duration,
    /// How often a working task is checked for a turn that ended without its
    /// Stop hook, and how long its conversation file must have been still.
    pub watchdog_every: Duration,
    pub watchdog_quiet: Duration,
    /// How long quitting waits for the processes to leave.
    pub quit_wait: Duration,
}

impl Default for Timing {
    fn default() -> Timing {
        let ms = Duration::from_millis;
        Timing {
            prompt_start_limit: ms(90_000),
            send_enter: ms(150),
            send_enter_max: ms(1500),
            send_retry: ms(1500),
            send_retries: 2,
            ready_poll: ms(200),
            ready_delay: ms(2500),
            ready_fallback: ms(15_000),
            redraw_delay: ms(250),
            idle_grace: ms(2500),
            esc_fast: ms(400),
            esc_slow: ms(2500),
            exit_wait: ms(5000),
            watchdog_every: ms(15_000),
            watchdog_quiet: ms(30_000),
            quit_wait: ms(4000),
        }
    }
}

/// Where Claude Code's own subagents go.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Subagents {
    /// Claude Code's own Agent tool is switched off.
    pub native_off: bool,
    /// The model its subagents run on.
    pub model: Option<String>,
    /// Their reasoning level.
    pub effort: Option<String>,
}

/// What the settings say about tasks, read at each start.
#[derive(Debug, Clone, Default)]
pub struct TaskSettings {
    /// The user's custom instructions.
    pub instructions: String,
    /// Whether new tasks start in Code Mode (the user also has to have
    /// accepted it in Claude Code).
    pub code_mode: bool,
    pub subagents: Subagents,
    /// The user's routes for a used up usage limit (`[{model, effort}]`).
    pub usage_fallback_routes: Value,
}

/// The MCP servers one start of Claude Code gets.
#[derive(Default)]
pub struct TaskMcp {
    /// Claude Code's `mcpServers`.
    pub servers: Map<String, Value>,
    /// What was granted for this start alone, such as the address of a server the
    /// app serves itself. Dropped once that process ended (or never started), maybe
    /// with the manager's lock held.
    pub lease: Option<Lease>,
}

pub type Lease = Box<dyn Any + Send>;

/// What a team leader's Claude Code starts with, in place of the user's standing
/// instructions, subagent route and a task's own MCP servers (the old teams-launch.js).
#[derive(Default)]
pub struct TeamLaunch {
    /// Added to Claude Code's own system prompt.
    pub instructions: String,
    /// Claude Code's `mcpServers`: the team's tools.
    pub mcp: TaskMcp,
    /// What it uses without asking, whatever the permission mode.
    pub allowed_tools: Vec<String>,
    /// Start in bypass mode, without Claude Code's warning dialog.
    pub bypass: bool,
}

/// What the Claude Code of a custom model's orchestrator starts with, in place of the user's
/// subagent route and a task's own MCP servers: its one way to delegate is the worker.
#[derive(Default)]
pub struct CustomLaunch {
    /// The orchestrator's model, as the custom model says now.
    pub model: String,
    /// Added to Claude Code's own system prompt, after the user's instructions.
    pub instructions: String,
    pub mcp: TaskMcp,
}

/// Why a team leader's Claude Code may not start; `None` when it may.
pub type Refusal = Pin<Box<dyn Future<Output = Option<String>> + Send>>;

/// What the manager needs from the server. Its methods are called with the
/// manager's lock held (but for [`Host::team_preflight`]): they must not call back into it.
pub trait Host: Send + Sync {
    /// Where the hooks report: `http://127.0.0.1:<port>/api/terminal-hook`.
    fn hook_url(&self) -> String;
    fn settings(&self) -> TaskSettings;
    /// The MCP servers the task `_task` in `workspace` gets at this start, such as
    /// image generation and desktop control.
    fn task_mcp(&self, _task: &str, _workspace: &Path) -> TaskMcp {
        TaskMcp::default()
    }
    /// The Claude Code model a custom model (`custom:<id>`) runs on; `None` when it is gone
    /// or its orchestrator is not Claude Code.
    fn custom_model(&self, _custom: &str) -> Option<String> {
        None
    }
    /// What the task starts with as a custom model's orchestrator. An error refuses the start:
    /// without its worker the orchestrator would do the work itself.
    fn custom_launch(
        &self,
        _task: &str,
        _custom: &str,
        _workspace: &Path,
    ) -> anyhow::Result<CustomLaunch> {
        anyhow::bail!("カスタムモデルを利用できません")
    }
    /// What the leader of a team (the task's `team` mark) starts with. An error refuses
    /// the start, as when the team is gone or moved on to another leader.
    fn team_launch(
        &self,
        _task: &str,
        _team: &Value,
        _workspace: &Path,
    ) -> anyhow::Result<TeamLaunch> {
        anyhow::bail!("チームを利用できません")
    }
    /// Asked before every start of a team leader, about the very `claude`, folder and
    /// environment it would start with: a refusal stops it (how Claude Code would be paid
    /// needs the user's consent). Refuses unless the server says otherwise.
    fn team_preflight(&self, _claude: PathBuf, _cwd: PathBuf, _env: Env) -> Refusal {
        Box::pin(async {
            Some("Claude Code の認証方法を確認してください。".to_string())
        })
    }
    /// A turn of some task ended, whether it finished, was stopped or lost its
    /// process. It may be said more than once of one turn.
    fn turn_ended(&self) {}
    fn event(&self, event: Event);
}

#[derive(Debug, Clone)]
pub enum Event {
    /// A task is new or changed.
    Terminal(Box<Summary>),
    Removed {
        id: String,
    },
    ApprovalNeeded {
        id: String,
        title: String,
    },
    /// What a hook said of a turn, told before the change it makes ([`Event::Terminal`]).
    Hook {
        id: String,
        report: HookReport,
    },
    /// A usage limit stopped a task's turn; [`Manager::end_switch`] must end what
    /// this begins, whether or not the work moves.
    UsageLimit {
        id: String,
        turn: Box<LimitedTurn>,
    },
    TurnFinished {
        id: String,
        title: String,
        /// It ended on an API error.
        failed: bool,
    },
}

/// What a hook said of a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookReport {
    /// Claude Code took a prompt; the marks name the app's messages it carries.
    Prompt {
        team_marks: Vec<String>,
        preset_marks: Vec<String>,
    },
    /// A turn ended with its Stop hook. `error`: on an API error (StopFailure), what
    /// Claude Code said of it, as JSON.
    Stopped { error: Option<String> },
}

/// What a message from outside the screen needs to know before it is typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    pub state: RunState,
    /// Idle unless it runs.
    pub activity: Activity,
    /// Its input box is up: what is typed now is taken.
    pub ready: bool,
    /// When the user last typed into it or answered one of its questions
    /// (milliseconds since the epoch; 0: never). What the app types is not counted.
    pub user_input_ms: i64,
    /// Agents and commands still working after its turn.
    pub background: usize,
}

/// One window showing tasks. `send` must only queue the frame.
#[derive(Clone)]
pub struct Viewer {
    pub key: u64,
    send: Arc<dyn Fn(&Value) + Send + Sync>,
}

impl Viewer {
    pub fn new(key: u64, send: impl Fn(&Value) + Send + Sync + 'static) -> Viewer {
        Viewer {
            key,
            send: Arc::new(send),
        }
    }

    pub fn send(&self, frame: &Value) {
        (self.send)(frame);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunState {
    /// The process is up.
    Running,
    /// It ended; its last screen stays.
    Exited,
    /// Not started since the app started.
    Stopped,
}

/// `TerminalSummary` in web/src/types.ts.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub id: String,
    pub workspace: String,
    pub title: String,
    pub session_id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub archived: bool,
    pub pinned: bool,
    pub state: RunState,
    pub activity: Activity,
    /// Background agents or commands still working after the turn ended (a
    /// restart of Claude Code would cut them off).
    pub background: usize,
    pub background_work: Vec<BackgroundWork>,
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub workspace_trust_required: bool,
    /// Chosen in Agent Planet (`None`: Claude Code's default), and what Claude
    /// Code reports using.
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
    pub model_in_use: Option<String>,
    pub effort_in_use: Option<String>,
    /// A team's leader or child; `None` for a task of its own.
    pub team: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_fallback_from: Option<Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub usage_fallback_interrupted: bool,
    /// Hidden while the switch is made: it is shown once it happened.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_to: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_fallback_error: Option<String>,
    pub score: Option<Score>,
}

/// A task of its own, as a side chat beside it needs it.
#[derive(Debug, Clone)]
pub struct SideSource {
    pub title: String,
    pub workspace: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Claude Code's session, which a side chat continues a copy of.
    pub session_id: String,
    /// Claude Code resumes such a session only in Code Mode, which `claude -p` refuses.
    pub code_mode: bool,
    pub working: bool,
}

/// The environment tasks start from.
pub type Environment = Arc<dyn Fn() -> Env + Send + Sync>;
/// Looks for the user's `claude` in an environment.
pub type FindClaude = Arc<dyn Fn(&Env) -> Option<PathBuf> + Send + Sync>;

pub struct Options {
    /// The saved list of tasks.
    pub store_file: PathBuf,
    /// Where the files passed to `claude` are written.
    pub data_dir: PathBuf,
    /// Claude Code's data folder, only read.
    pub claude_home: PathBuf,
    /// Claude Code's `.claude.json`, only read.
    pub claude_config: PathBuf,
    /// The program the hooks run (the server itself).
    pub hook_program: PathBuf,
    pub spawner: Arc<dyn PtySpawner>,
    pub environment: Environment,
    pub find_claude: FindClaude,
    pub host: Arc<dyn Host>,
    pub pricer: Arc<dyn Pricer>,
    pub timing: Timing,
}

/// One start of Claude Code for a task.
struct Live {
    /// Tells this start from the task's earlier and later ones.
    generation: u64,
    process: Arc<dyn PtyProcess>,
    screen: Mirror,
    decoder: io::Utf8Stream,
    secret: String,
    size: Size,
    alive: bool,
    activity: Activity,
    exit_code: Option<i32>,
    /// The window whose size the terminal has, and the sizes of the others.
    controller: Option<u64>,
    sizes: HashMap<u64, Size>,
    /// What Claude Code reports using.
    model: Option<String>,
    effort: Option<String>,
    background: Background,
    started: Instant,
    started_ms: i64,
    /// When Claude Code said its session started.
    session: Option<Instant>,
    /// When someone last typed into it, the app's own messages included.
    input_ms: i64,
    /// As `input_ms`, for the user's typing and answers only.
    user_input_ms: i64,
    /// When the turn now working began: an idle report from before it says
    /// nothing about it.
    running_ms: i64,
    /// A message was half typed: sending more could join them.
    send_blocked: bool,
    /// Started on a prompt: working from the start, until its turn is seen.
    prompt_pending: bool,
    trust_required: bool,
    question: Option<prompts::Pending>,
    /// Changes whenever someone types, so a stale click on a dialog is refused.
    dialog_revision: u64,
    stop_requested: bool,
    /// Being started again with other settings: not shown as ended meanwhile.
    replacing: bool,
    /// Redraws asked for; only the last one runs.
    redraw: u64,
    exited: watch::Sender<bool>,
    /// See [`fallback::UsageTurn`].
    usage_turn: Option<fallback::UsageTurn>,
    /// Messages to type, one at a time.
    messages: Option<mpsc::UnboundedSender<send::Message>>,
    /// See [`TaskMcp::lease`].
    lease: Option<Lease>,
}

#[derive(Default)]
struct State {
    records: Vec<Record>,
    live: HashMap<String, Live>,
    /// The windows showing each task.
    viewers: HashMap<String, HashMap<u64, Viewer>>,
    defaults: Defaults,
    generations: u64,
    /// Numbers the turns watched for a usage limit, and their switches.
    usage_turns: u64,
    /// The switches being made, by source task.
    switches: HashMap<String, fallback::Switch>,
    closing: bool,
    /// Processes of deleted tasks that have not ended yet, by their start. Quitting waits for
    /// them too: when the app leaves while a console just closed on a program still starting,
    /// Windows can leave that program running.
    leaving: HashMap<u64, watch::Sender<bool>>,
}

impl State {
    fn record(&self, id: &str) -> Option<&Record> {
        self.records.iter().find(|record| record.id == id)
    }

    fn record_mut(&mut self, id: &str) -> Option<&mut Record> {
        self.records.iter_mut().find(|record| record.id == id)
    }

    /// The live process, when it is still the start `generation`.
    fn live_mut(&mut self, id: &str, generation: u64) -> Option<&mut Live> {
        self.live
            .get_mut(id)
            .filter(|live| live.generation == generation)
    }

    fn broadcast(&self, id: &str, frame: &Value) {
        for viewer in self.viewers.get(id).into_iter().flat_map(HashMap::values) {
            viewer.send(frame);
        }
    }
}

struct Inner {
    options: Options,
    state: Mutex<State>,
    saver: Saver,
    transcripts: Transcripts,
    watchers: Watchers<Viewer>,
    watching: Notify,
    runtime: Handle,
    tasks: Mutex<Vec<AbortHandle>>,
    /// A damaged list was moved aside at load.
    recovery: Option<String>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for task in self.tasks.get_mut().unwrap_or_else(|e| e.into_inner()) {
            task.abort();
        }
    }
}

/// The Claude Code tasks. Cloning shares them.
#[derive(Clone)]
pub struct Manager {
    inner: Arc<Inner>,
}

pub(crate) fn not_found() -> anyhow::Error {
    anyhow::anyhow!("Claude Code のタスクが見つかりません")
}

/// The team a task leads (`{id, role}`); `None` for a task of its own.
fn team_of(record: &Record) -> Option<&Value> {
    record.extra.get("team").filter(|team| !team.is_null())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Compares a hook's secret in the same time whatever it holds.
fn same_secret(given: &str, secret: &str) -> bool {
    given.len() == secret.len()
        && given
            .bytes()
            .zip(secret.bytes())
            .fold(0u8, |difference, (a, b)| difference | (a ^ b))
            == 0
}

impl Manager {
    /// Reads the saved tasks and writes the settings file. Must be called
    /// inside a Tokio runtime.
    pub fn load(options: Options) -> anyhow::Result<Manager> {
        let saved =
            store::load(&options.store_file).context("Claude Code のタスクの一覧を読めません")?;
        let recovery = match (saved.damaged, saved.skipped) {
            (Some(aside), _) => Some(format!(
                "Claude Code のタスクの一覧が壊れていたため、{} に退避しました。",
                aside.display()
            )),
            (None, Some((unread, aside))) => Some(format!(
                "Claude Code のタスクの一覧に読めない記録が {unread} 件あったため、元の一覧を {} に残しました。",
                aside.display()
            )),
            (None, None) => None,
        };
        let defaults = Defaults {
            model: saved
                .defaults
                .model
                .filter(|model| launch::valid_model(model)),
            effort: saved
                .defaults
                .effort
                .filter(|effort| crate::EFFORTS.contains(&effort.as_str())),
            custom: saved.defaults.custom,
        };
        let saver = Saver::new(options.store_file.clone())?;
        let mut records = saved.terminals;
        // A switch the app's end cut off is never carried on: it is shown as cut off.
        let mut cut_off = false;
        for record in &mut records {
            if record.usage_fallback_pending || record.usage_fallback_preparing {
                record.usage_fallback_pending = false;
                record.usage_fallback_preparing = false;
                record.usage_fallback_interrupted = true;
                cut_off = true;
            }
        }
        if cut_off {
            saver.write(&defaults, records.iter());
        }
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                records,
                defaults,
                ..State::default()
            }),
            saver,
            transcripts: Transcripts::default(),
            watchers: Watchers::default(),
            watching: Notify::new(),
            runtime: Handle::current(),
            tasks: Mutex::new(Vec::new()),
            options,
            recovery,
        });
        let manager = Manager { inner };
        manager.spawn_watching();
        manager.spawn_watchdog();
        Ok(manager)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn options(&self) -> &Options {
        &self.inner.options
    }

    fn timing(&self) -> &Timing {
        &self.inner.options.timing
    }

    fn weak(&self) -> Weak<Inner> {
        Arc::downgrade(&self.inner)
    }

    fn upgrade(weak: &Weak<Inner>) -> Option<Manager> {
        weak.upgrade().map(|inner| Manager { inner })
    }

    fn keep(&self, task: AbortHandle) {
        self.inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(task);
    }

    /// Tells the windows reading a conversation that its file changed.
    fn spawn_watching(&self) {
        let weak = self.weak();
        let task = self.inner.runtime.spawn(async move {
            loop {
                let Some(manager) = Manager::upgrade(&weak) else {
                    return;
                };
                if manager.inner.watchers.is_empty() {
                    // The waiting future must not keep the manager alive.
                    let inner = manager.inner.clone();
                    drop(manager);
                    inner.watching.notified().await;
                    continue;
                }
                for (viewer, id) in manager.inner.watchers.check(Instant::now()) {
                    viewer.send(&json!({ "event": "termConversation", "terminalId": id }));
                }
                drop(manager);
                tokio::time::sleep(CHECK_EVERY).await;
            }
        });
        self.keep(task.abort_handle());
    }

    fn save(&self, state: &State) {
        self.inner
            .saver
            .write(&state.defaults, state.records.iter());
    }

    fn summary_of(&self, state: &State, record: &Record) -> Summary {
        let live = state.live.get(&record.id);
        let alive = live.filter(|live| live.alive);
        let now = Instant::now();
        let background_work = alive.map_or_else(Vec::new, |live| live.background.list(now));
        Summary {
            id: record.id.clone(),
            workspace: record.workspace.clone(),
            title: record.title.clone(),
            session_id: record.session_id.clone(),
            created_at: record.created_at,
            updated_at: record.updated_at,
            archived: record.archived,
            pinned: record.pinned,
            state: match live {
                Some(live) if live.alive => RunState::Running,
                Some(_) => RunState::Exited,
                None => RunState::Stopped,
            },
            activity: alive.map_or(Activity::Idle, |live| live.activity),
            background: background_work.len(),
            background_work,
            exit_code: live.and_then(|live| live.exit_code),
            workspace_trust_required: live.is_some_and(|live| live.trust_required),
            model: record.model.clone(),
            effort: record.effort.clone(),
            custom: record.custom.clone(),
            model_in_use: live.and_then(|live| live.model.clone()),
            effort_in_use: live.and_then(|live| live.effort.clone()),
            team: record.extra.get("team").cloned().unwrap_or(Value::Null),
            usage_fallback_from: record.usage_fallback_from.clone(),
            usage_fallback_interrupted: record.usage_fallback_interrupted,
            fallback_to: record
                .fallback_to
                .clone()
                .filter(|_| !record.usage_fallback_preparing),
            usage_fallback_error: record.usage_fallback_error.clone(),
            score: record.score,
        }
    }

    /// Tells every window that the task changed. Nothing is said of a task in the middle
    /// of a switch: its new one is hidden, and the source shows how it came out.
    fn changed(&self, state: &State, id: &str) {
        if let Some(record) = state
            .record(id)
            .filter(|record| !record.usage_fallback_pending && !record.usage_fallback_preparing)
        {
            let summary = self.summary_of(state, record);
            self.options()
                .host
                .event(Event::Terminal(Box::new(summary)));
        }
    }

    pub fn summary(&self, id: &str) -> anyhow::Result<Summary> {
        let state = self.state();
        let record = state.record(id).ok_or_else(not_found)?;
        Ok(self.summary_of(&state, record))
    }

    /// `None` for an unknown task.
    pub fn status(&self, id: &str) -> Option<Status> {
        let state = self.state();
        state.record(id)?;
        let live = state.live.get(id);
        let alive = live.filter(|live| live.alive);
        let now = Instant::now();
        let ready = alive.is_some_and(|live| {
            let since = match live.session {
                Some(session) => (session, self.timing().ready_delay),
                None => (live.started, self.timing().ready_fallback),
            };
            !live.trust_required && now.duration_since(since.0) >= since.1
        });
        Some(Status {
            state: match live {
                Some(live) if live.alive => RunState::Running,
                Some(_) => RunState::Exited,
                None => RunState::Stopped,
            },
            activity: alive.map_or(Activity::Idle, |live| live.activity),
            ready,
            user_input_ms: live.map_or(0, |live| live.user_input_ms),
            background: alive.map_or(0, |live| live.background.len(now)),
        })
    }

    /// None for a task a side chat cannot stand beside: a team's, or a switch's new task
    /// that is still hidden.
    pub fn side_source(&self, id: &str) -> Option<SideSource> {
        let state = self.state();
        let record = state.record(id)?;
        if team_of(record).is_some() || record.usage_fallback_pending {
            return None;
        }
        let summary = self.summary_of(&state, record);
        Some(SideSource {
            title: summary.title,
            workspace: record.workspace.clone(),
            model: record.model.clone(),
            effort: record.effort.clone(),
            session_id: record.session_id.clone(),
            code_mode: record.code_mode,
            working: summary.activity == Activity::Running,
        })
    }

    /// The tasks, the latest first.
    pub fn list(&self) -> Vec<Summary> {
        let state = self.state();
        let mut list: Vec<Summary> = state
            .records
            .iter()
            .filter(|record| !record.usage_fallback_pending)
            .map(|record| self.summary_of(&state, record))
            .collect();
        list.sort_by_key(|summary| std::cmp::Reverse(summary.updated_at));
        list
    }

    /// Whether Claude works in any task, so the app must not quit. A turn that
    /// ended can leave background agents running; they end with the process.
    pub fn busy(&self) -> bool {
        let now = Instant::now();
        let state = self.state();
        !state.switches.is_empty()
            || state.live.values().any(|live| {
                live.alive && (live.activity == Activity::Running || live.background.len(now) > 0)
            })
    }

    /// What the user should hear about the saved list.
    pub fn recovery(&self) -> Option<&str> {
        self.inner.recovery.as_deref()
    }

    pub fn claude_home(&self) -> &Path {
        &self.options().claude_home
    }

    /// The skills a task's `/` picker offers.
    pub fn skills(&self, id: &str) -> anyhow::Result<Vec<crate::skills::Skill>> {
        let workspace = {
            let state = self.state();
            let record = state.record(id).ok_or_else(not_found)?;
            PathBuf::from(&record.workspace)
        };
        Ok(crate::skills::list(&self.options().claude_home, &workspace))
    }

    /// Whether the user accepted Code Mode in Claude Code.
    pub fn code_mode_consented(&self) -> bool {
        launch::code_mode_consented(&self.options().claude_config)
    }

    /// The conversation as chat turns: all of it for a viewer's first read,
    /// then what changed after its last (`epoch`, `since`). A `viewer` is told
    /// when the file changes (`termConversation`). Also the conversation file's
    /// path, `None` before Claude Code writes it.
    pub async fn conversation(
        &self,
        id: &str,
        epoch: Option<String>,
        since: u64,
        viewer: Option<Viewer>,
    ) -> anyhow::Result<(Snapshot, Option<PathBuf>)> {
        let (transcript_path, session, scores) = {
            let state = self.state();
            let record = state.record(id).ok_or_else(not_found)?;
            (
                record.transcript_path.clone(),
                record.session_id.clone(),
                record.response_scores.clone(),
            )
        };
        let manager = self.clone();
        let task = id.to_string();
        let (snapshot, file) = tokio::task::spawn_blocking(move || {
            let Some(file) = manager.transcript_file(transcript_path.as_deref(), &session) else {
                return Ok((Snapshot::none(), None));
            };
            if let Some(viewer) = viewer {
                manager
                    .inner
                    .watchers
                    .see(&task, &file, viewer.key, viewer, Instant::now());
                manager.inner.watching.notify_one();
            }
            manager
                .inner
                .transcripts
                .read(
                    &file,
                    epoch.as_deref(),
                    since,
                    &scores,
                    manager.options().pricer.as_ref(),
                )
                .map(|snapshot| (snapshot, Some(file)))
        })
        .await
        .context("会話の読み取りが止まりました")?
        .context("会話のファイルを読めません")?;
        if file.is_some() {
            self.keep_score(id);
        }
        Ok((snapshot, file))
    }

    fn keep_score(&self, id: &str) {
        let mut state = self.state();
        let Some(record) = state.record_mut(id) else {
            return;
        };
        let score = {
            let scores = record
                .response_scores
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            crate::usage::total(&scores)
        };
        if record.score != Some(score) {
            record.score = Some(score);
            self.save(&state);
            self.changed(&state, id);
        }
    }

    /// The file Claude Code keeps a session's conversation in.
    fn transcript_file(&self, reported: Option<&str>, session: &str) -> Option<PathBuf> {
        if let Some(file) = reported.map(PathBuf::from).filter(|file| file.is_file()) {
            return Some(file);
        }
        // Claude Code names it after the session, in a folder per project.
        let safe = !session.is_empty()
            && session
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-');
        if !safe {
            return None;
        }
        let name = format!("{session}.jsonl");
        std::fs::read_dir(self.options().claude_home.join("projects"))
            .ok()?
            .flatten()
            .map(|folder| folder.path().join(&name))
            .find(|file| file.is_file())
    }

    /// Reads the conversation again in the background, for the task's score.
    fn refresh_score(&self, id: &str) {
        let manager = self.clone();
        let id = id.to_string();
        self.inner.runtime.spawn(async move {
            if let Err(error) = manager.conversation(&id, None, 0, None).await {
                tracing::debug!("cannot score the Claude Code task {id}: {error:#}");
            }
        });
    }

    /// Ends every Claude Code (the app quits) and saves the tasks.
    pub async fn shutdown(&self) {
        let (mut waiting, ids) = {
            let mut state = self.state();
            state.closing = true;
            for switch in state.switches.values_mut() {
                switch.cancelled = true;
            }
            let mut waiting: Vec<_> = state
                .leaving
                .values()
                .map(watch::Sender::subscribe)
                .collect();
            let ids: Vec<String> = state.live.keys().cloned().collect();
            for (id, live) in &mut state.live {
                prompts::end(live, None);
                if live.alive {
                    let background = live.background.len(Instant::now());
                    tracing::info!(
                        "terminal {id}: ending Claude Code: the app is quitting ({background} in the background)"
                    );
                    waiting.push(live.exited.subscribe());
                    live.process.kill();
                }
            }
            (waiting, ids)
        };
        let all_left = async {
            for exited in &mut waiting {
                let _ = exited.wait_for(|exited| *exited).await;
            }
        };
        if tokio::time::timeout(self.timing().quit_wait, all_left)
            .await
            .is_err()
        {
            tracing::warn!("a Claude Code did not end in time");
        }
        for id in ids {
            let _ = self.conversation(&id, None, 0, None).await;
        }
        self.flush().await;
    }

    /// Waits until what was changed so far is saved.
    pub async fn flush(&self) {
        // A failure is logged by the saving thread.
        let _ = self.flush_checked().await;
    }

    /// As [`Manager::flush`], saying when the list could not be written.
    pub async fn flush_checked(&self) -> anyhow::Result<()> {
        let manager = self.clone();
        tokio::task::spawn_blocking(move || manager.inner.saver.flush())
            .await?
            .map_err(|failure| anyhow::anyhow!(failure))
    }
}
