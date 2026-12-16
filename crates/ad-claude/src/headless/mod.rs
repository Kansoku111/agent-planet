//! Claude Code without its terminal (the old claude-runner.js): `claude -p` writing its
//! events as JSON lines, one process per turn, each resuming the same conversation. A turn's
//! end, reply and tool calls come from Claude Code's own output, not from hooks or the screen,
//! and a message is handed over on stdin. Team children and delegated workers run this way;
//! nothing in the server uses it yet.
//!
//! A check before each turn ([`Preflight`], see [`crate::auth`]) may refuse it: the init event
//! comes too late to prevent billing. Credentials are inherited, never chosen or replaced here.
//!
//! One lock guards the sessions and their running turns; it is never held across an await.
//! Events go through a channel, so they arrive in order and without the lock.
//!
//! A session of [`Cli::Agy`] runs Antigravity's `agy` the same way (see [`crate::agy`]): its own
//! flags and output (`run/agy.rs`), no check before the turn, and no message added to a running
//! turn, since AGY takes a later line on stdin as a turn of its own.

mod events;
mod files;
pub(crate) mod process;
mod run;
mod session;

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use uuid::Uuid;

use crate::launch::{self, Env};
use crate::manager::{Environment, FindClaude};
use crate::speed::Speed;
use crate::transcript::{BackgroundWork, Prompt as TurnPrompt, Turn, TurnStatus};
use crate::usage::{Pricer, Score};

pub use events::{ResultUsage, apply_event};
pub(crate) use process::no_window;
pub use run::{Report, Waits};

use files::Files;
use process::Process;
use run::{Ended, Run};
use session::Session;

/// Turns kept per session; Claude Code keeps the whole conversation itself.
const TURNS_KEPT: usize = 60;
/// How long a stopped run may take to end before it is killed outright, and how long the
/// app's end waits for the runs.
const KILL_WAIT: Duration = Duration::from_secs(5);
/// How long after Claude Code ended its last output is waited for (a command it left running
/// can keep the pipe open).
const DRAIN: Duration = Duration::from_secs(2);
/// A turn whose check before the start failed: nothing billable runs.
const CHECK_FAILED: &str =
    "Claude Code の認証確認に失敗しました。チームの設定で再確認してください。";
const NOT_FOUND: &str = "このセッションは見つかりません";

/// Which CLI a session runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Cli {
    #[default]
    Claude,
    /// Antigravity's `agy` (see [`crate::agy`]).
    Agy,
}

impl Cli {
    /// Its name in messages.
    pub fn name(self) -> &'static str {
        match self {
            Cli::Claude => "Claude Code",
            Cli::Agy => "Antigravity",
        }
    }

    pub fn is_claude(&self) -> bool {
        *self == Cli::Claude
    }

    fn not_found(self) -> &'static str {
        match self {
            Cli::Claude => {
                "Claude Code（claude コマンド）が見つかりません。インストールしてから使ってください"
            }
            Cli::Agy => {
                "Antigravity（agy コマンド）が見つかりません。インストールしてから使ってください"
            }
        }
    }
}

/// Claude Code's flags for a worker the app drives with nobody at a terminal (the old
/// claude-worker-args.js).
pub fn worker_args(writable: bool, instructions: &str) -> Vec<String> {
    let mut args = vec![
        "--permission-mode",
        "bypassPermissions",
        "--strict-mcp-config",
        "--no-chrome",
        "--disallowedTools",
        "Agent,Task,Workflow,SendMessage,RemoteTrigger,CronCreate,ScheduleWakeup,AskUserQuestion,EnterPlanMode,ExitPlanMode",
    ];
    if !writable {
        args.extend(["--tools", "Read,Glob,Grep,WebSearch,WebFetch"]);
    }
    args.extend(["--append-system-prompt", instructions]);
    args.into_iter().map(str::to_string).collect()
}

/// Claude Code's flags for a side chat: only the tools that read files and the web, and no
/// MCP server (the old side-chat.js). Not `--permission-mode plan`, which ran a session
/// pinned to Haiku on Sonnet.
pub fn side_chat_args() -> Vec<String> {
    [
        "--tools",
        "Read,Glob,Grep,WebSearch,WebFetch",
        "--strict-mcp-config",
        "--no-chrome",
        "--permission-mode",
        "bypassPermissions",
    ]
    .map(str::to_string)
    .to_vec()
}

/// What the check before a turn is told.
pub struct PreflightRequest {
    pub session: SessionSummary,
    pub claude: PathBuf,
    pub cwd: PathBuf,
    /// What Claude Code would start with.
    pub env: Env,
}

/// `Some(why)` refuses the turn. An error refuses it too.
pub type Preflight = Arc<
    dyn Fn(PreflightRequest) -> Pin<Box<dyn Future<Output = anyhow::Result<Option<String>>> + Send>>
        + Send
        + Sync,
>;

pub struct RunnerOptions {
    /// One file per session: its settings and recent turns.
    pub dir: PathBuf,
    /// What runs start from.
    pub environment: Environment,
    pub find_claude: FindClaude,
    /// Where `agy` is, for sessions of [`Cli::Agy`].
    pub find_agy: FindClaude,
    pub pricer: Arc<dyn Pricer>,
    pub preflight: Option<Preflight>,
    pub waits: Waits,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub id: String,
    pub workspace: String,
    pub session_id: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub model_in_use: Option<String>,
    /// `running` or `idle`.
    pub state: &'static str,
    pub last_status: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub score: Score,
    #[serde(skip_serializing_if = "Cli::is_claude")]
    pub cli: Cli,
}

#[derive(Debug, Clone, Default)]
pub struct NewSession {
    pub cli: Cli,
    pub workspace: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// More flags for every turn (see [`worker_args`]).
    pub args: Vec<String>,
    /// A conversation the first turn continues a copy of (`--fork-session`), leaving it be.
    /// Claude Code only.
    pub fork_from: Option<String>,
    /// AGY only, which has no flag for a system prompt: sent before the first message of the
    /// conversation, which keeps it from then on.
    pub instructions: String,
}

/// What a turn starts with besides its text.
#[derive(Debug, Clone, Default)]
pub struct Extras {
    /// The pictures shown with the message (`ImageRef`s); their content goes in `blocks`.
    pub images: Vec<Value>,
    /// Content blocks sent after the text.
    pub blocks: Vec<Value>,
    /// Text sent before the message but not shown as the user's.
    pub prefix: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RunnerEvent {
    Session(SessionSummary),
    /// A turn (`Turn` in web/src/types.ts) changed.
    Turn {
        id: String,
        turn: Value,
    },
    /// How fast the running turn's reply arrives (`turnSpeed`); None while a tool runs. The
    /// rate a turn ends with comes with its `Turn`.
    Speed {
        id: String,
        turn_id: String,
        speed: Option<Speed>,
    },
    /// A turn ended. `score` is the session's up to it.
    Finished {
        id: String,
        report: Report,
        score: Score,
    },
    /// The subscription's limit windows (`ClaudeLimits`), as a run reported them; a window
    /// it does not carry keeps its earlier reading.
    RateLimits(Value),
    Removed {
        id: String,
    },
}

enum Command {
    Write(String),
    Stop,
}

struct Live {
    run: Run,
    commands: mpsc::UnboundedSender<Command>,
    /// The session's score before this turn: kept here for a session removed while it runs.
    before: Score,
}

#[derive(Default)]
struct State {
    sessions: HashMap<String, Session>,
    live: HashMap<String, Live>,
    closing: bool,
}

struct Inner {
    options: RunnerOptions,
    state: Mutex<State>,
    files: Files,
    events: mpsc::UnboundedSender<RunnerEvent>,
    /// How many turns run, for the app's end to wait on.
    running: watch::Sender<usize>,
}

/// The sessions run without a terminal. Cloning shares them.
#[derive(Clone)]
pub struct Runner(Arc<Inner>);

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Runner {
    /// Reads the saved sessions. A turn the app's end cut off is marked so.
    pub fn load(
        options: RunnerOptions,
    ) -> anyhow::Result<(Runner, mpsc::UnboundedReceiver<RunnerEvent>)> {
        std::fs::create_dir_all(&options.dir)?;
        let state = State {
            sessions: session::load(&options.dir)?,
            ..State::default()
        };
        let (events, received) = mpsc::unbounded_channel();
        let runner = Runner(Arc::new(Inner {
            options,
            state: Mutex::new(state),
            files: Files::new()?,
            events,
            running: watch::Sender::new(0),
        }));
        Ok((runner, received))
    }

    pub fn get(&self, id: &str) -> Option<SessionSummary> {
        let state = self.0.lock();
        let session = state.sessions.get(id)?;
        Some(session.summary(state.live.contains_key(id)))
    }

    /// Every saved session.
    pub fn ids(&self) -> Vec<String> {
        self.0.lock().sessions.keys().cloned().collect()
    }

    /// The kept turns, the running one last.
    pub fn turns(&self, id: &str) -> Option<Vec<Value>> {
        let state = self.0.lock();
        let mut turns = state.sessions.get(id)?.turns.clone();
        if let Some(live) = state.live.get(id) {
            turns.push(json!(live.run.turn));
        }
        Some(turns)
    }

    pub fn running(&self, id: &str) -> bool {
        self.0.lock().live.contains_key(id)
    }

    /// Whether the session's conversation has begun: Claude Code (or AGY) took a message.
    /// A run refused before that (no program, a sign-in to confirm) leaves it unstarted.
    pub fn started(&self, id: &str) -> Option<bool> {
        self.0
            .lock()
            .sessions
            .get(id)
            .map(|session| session.started)
    }

    pub fn busy(&self) -> bool {
        !self.0.lock().live.is_empty()
    }

    /// A new session in a folder; Claude Code starts on its first [`Runner::run`].
    pub fn create(&self, new: NewSession) -> SessionSummary {
        let now = now_ms();
        let agy = new.cli == Cli::Agy;
        let session = Session {
            id: Uuid::new_v4().to_string(),
            // AGY names its conversation itself; this one is replaced by that at the start.
            session_id: Uuid::new_v4().to_string(),
            cli: new.cli,
            workspace: new.workspace,
            model: new.model,
            effort: new.effort,
            args: new.args,
            created_at: now,
            updated_at: now,
            fork_from: new.fork_from.filter(|from| !from.is_empty() && !agy),
            instructions: if agy { new.instructions } else { String::new() },
            ..Session::default()
        };
        let mut state = self.0.lock();
        let summary = session.summary(false);
        self.0.save(&session, None);
        state.sessions.insert(session.id.clone(), session);
        self.0.send(RunnerEvent::Session(summary.clone()));
        summary
    }

    /// Changes an idle session.
    fn change(
        &self,
        id: &str,
        change: impl FnOnce(&mut Session),
    ) -> anyhow::Result<SessionSummary> {
        let mut state = self.0.lock();
        if state.live.contains_key(id) {
            bail!("作業中です。終わってから変更してください");
        }
        let session = state
            .sessions
            .get_mut(id)
            .ok_or_else(|| anyhow!(NOT_FOUND))?;
        change(session);
        self.0.save(session, None);
        Ok(session.summary(false))
    }

    /// The flags of later turns; the conversation stays.
    pub fn set_args(&self, id: &str, args: Vec<String>) -> anyhow::Result<()> {
        self.change(id, |session| session.args = args)?;
        Ok(())
    }

    /// The model and level of later turns; the conversation stays.
    pub fn configure(
        &self,
        id: &str,
        model: Option<String>,
        effort: Option<String>,
    ) -> anyhow::Result<()> {
        let summary = self.change(id, |session| {
            session.model = model;
            session.effort = effort;
        })?;
        self.0.send(RunnerEvent::Session(summary));
        Ok(())
    }

    /// Starts a turn on `text`. Must be called inside a Tokio runtime. How it goes, a start
    /// that fails included, is told by events.
    pub fn run(&self, id: &str, text: &str, extras: Extras) -> anyhow::Result<SessionSummary> {
        let inner = &self.0;
        let mut guard = inner.lock();
        let state = &mut *guard;
        if state.closing {
            bail!("Agent Planet を終了しています");
        }
        let session = state
            .sessions
            .get_mut(id)
            .ok_or_else(|| anyhow!(NOT_FOUND))?;
        if state.live.contains_key(id) {
            bail!("作業中です。終わってから送ってください");
        }
        let cli = session.cli;
        let mut env = (inner.options.environment)();
        let find = match cli {
            Cli::Claude => &inner.options.find_claude,
            Cli::Agy => &inner.options.find_agy,
        };
        let claude = find(&env).ok_or_else(|| anyhow!(cli.not_found()))?;
        // Past the plan's quota, AGY's own setting would move the run onto paid credits.
        if cli == Cli::Agy && crate::agy::credits_on(&env) {
            bail!(crate::agy::CREDITS_ON);
        }
        env.remove_session_markers();
        let command =
            launch::command_for(&claude, session.arguments(), &env, &|file| file.is_file())
                .map_err(|error| anyhow!("{} を起動できませんでした: {error}", cli.name()))?;
        let content = if cli == Cli::Agy {
            // Pictures do not go through AGY's stream input; only the words do.
            let first = (!session.started).then_some(session.instructions.as_str());
            let parts = [first.unwrap_or(""), &extras.prefix, text];
            let parts: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();
            Value::from(parts.join("\n\n"))
        } else if extras.blocks.is_empty() && extras.prefix.is_empty() {
            Value::from(text)
        } else {
            let part =
                |text: &str| (!text.is_empty()).then(|| json!({ "type": "text", "text": text }));
            let parts = part(&extras.prefix).into_iter().chain(part(text));
            Value::Array(parts.chain(extras.blocks).collect())
        };
        let now = now_ms();
        let turn = Turn {
            id: Uuid::new_v4().to_string(),
            started_at: now,
            ended_at: None,
            status: TurnStatus::Running,
            stop_reason: None,
            error: None,
            user: TurnPrompt {
                text: text.to_string(),
                images: extras.images,
                notification: false,
            },
            items: Vec::new(),
            usage: None,
            total_score: None,
            background: Vec::new(),
            output_speed: None,
            timing: None,
            rev: 0,
        };
        let before = session.score_so_far();
        session.score = Some(before);
        session.unheard = None;
        // Room for this turn.
        let over = session.turns.len().saturating_sub(TURNS_KEPT - 1);
        session.turns.drain(..over);
        session.updated_at = now;
        let first = turn_json(&turn);
        inner.save(session, Some(&first));
        let summary = session.summary(true);
        let cwd = PathBuf::from(&session.workspace);
        let (commands, received) = mpsc::unbounded_channel();
        state.live.insert(
            id.to_string(),
            Live {
                run: {
                    let mut run = Run::new(turn, inner.options.waits, cli);
                    run.agy_read_only = cli == Cli::Agy && crate::agy::read_only(&session.args);
                    run
                },
                commands,
                before,
            },
        );
        inner.running.send_replace(state.live.len());
        inner.send(RunnerEvent::Session(summary.clone()));
        inner.send(RunnerEvent::Turn {
            id: id.to_string(),
            turn: first,
        });
        // The check is of Claude Code's sign-in.
        let preflight = inner
            .options
            .preflight
            .clone()
            .filter(|_| cli == Cli::Claude);
        let check = preflight.map(|check| {
            let request = PreflightRequest {
                session: summary.clone(),
                claude,
                cwd: cwd.clone(),
                env: env.clone(),
            };
            (check, request)
        });
        let start = Start {
            command,
            cwd,
            env,
            prompt: match cli {
                Cli::Claude => run::user_line(&content, None),
                Cli::Agy => run::agy_line(&content),
            },
            // AGY would take another line as a turn of its own after this one.
            close_input: cli == Cli::Agy,
        };
        tokio::spawn(drive(inner.clone(), id.to_string(), check, start, received));
        Ok(summary)
    }

    /// Adds a message to the running turn: Claude Code reads it at the next step of the work,
    /// or as a turn of its own right after; either way it shows in this turn once taken.
    /// False when no turn can take it; the caller keeps it for the next one.
    pub fn steer(&self, id: &str, text: &str) -> bool {
        let mut state = self.0.lock();
        let Some(live) = state.live.get_mut(id) else {
            return false;
        };
        let Some(line) = live.run.steer(text) else {
            return false;
        };
        // Before the process starts, it waits in the channel, behind the prompt.
        live.commands.send(Command::Write(line)).is_ok()
    }

    /// What the running turn waits for in the background, having answered.
    pub fn waiting(&self, id: &str) -> Vec<BackgroundWork> {
        let state = self.0.lock();
        let live = state.live.get(id);
        live.map_or_else(Vec::new, |live| live.run.turn.background.clone())
    }

    /// Stops the running turn; its conversation stays, and the next run resumes it.
    pub fn stop(&self, id: &str) -> bool {
        let mut state = self.0.lock();
        let Some(live) = state.live.get_mut(id) else {
            return false;
        };
        live.run.stop();
        if let Some(speed) = live.run.speed_changed() {
            self.0.send_speed(id, &live.run, speed);
        }
        let _ = live.commands.send(Command::Stop);
        true
    }

    /// Stops a session's turn and forgets the session. Claude Code's own record stays.
    pub fn remove(&self, id: &str) -> bool {
        self.stop(id);
        let mut state = self.0.lock();
        if state.sessions.remove(id).is_none() {
            return false;
        }
        self.0.files.remove(self.0.file(id));
        self.0.send(RunnerEvent::Removed { id: id.to_string() });
        true
    }

    /// The [`RunnerEvent::Finished`] of an answer that was in when the app closed, which
    /// nobody heard then. Given once.
    pub fn take_unheard(&self, id: &str) -> Option<RunnerEvent> {
        let mut state = self.0.lock();
        let session = state.sessions.get_mut(id)?;
        let unheard = session.unheard.take()?;
        self.0.save(session, None);
        Some(RunnerEvent::Finished {
            id: id.to_string(),
            report: Report {
                status: TurnStatus::Done,
                text: unheard.text,
                error: None,
                denials: unheard.denials,
                usage: None,
            },
            score: session.score_so_far(),
        })
    }

    /// Ends every running turn (the app is closing); each is saved as cut off, unless it
    /// had answered and only waited for the background.
    pub async fn shutdown(&self) {
        {
            let mut state = self.0.lock();
            state.closing = true;
            for live in state.live.values_mut() {
                live.run.stop();
                let _ = live.commands.send(Command::Stop);
            }
        }
        let mut running = self.0.running.subscribe();
        let _ = tokio::time::timeout(KILL_WAIT, running.wait_for(|count| *count == 0)).await;
        self.flush().await;
    }

    /// Waits until what was changed so far is saved.
    pub async fn flush(&self) {
        let _ = self.0.files.flushed().await;
    }
}

fn turn_json(turn: &Turn) -> Value {
    json!(turn)
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn file(&self, id: &str) -> PathBuf {
        self.options.dir.join(format!("{id}.json"))
    }

    /// `running`: the turn not yet among the session's own.
    fn save(&self, session: &Session, running: Option<&Value>) {
        match session.to_file(running) {
            Ok(content) => self.files.write(self.file(&session.id), content),
            Err(error) => tracing::warn!("cannot save a Claude Code session: {error}"),
        }
    }

    fn send(&self, event: RunnerEvent) {
        // Nobody listening is no reason to stop the work.
        let _ = self.events.send(event);
    }

    /// One line of output. True when the input is to be closed.
    fn on_line(&self, id: &str, line: &[u8]) -> bool {
        let text = String::from_utf8_lossy(line);
        let Ok(event) = serde_json::from_str::<Value>(text.trim()) else {
            return false;
        };
        let mut guard = self.lock();
        let state = &mut *guard;
        let Some(live) = state.live.get_mut(id) else {
            return false;
        };
        let now = now_ms();
        let effects = live.run.on_event(
            &event,
            self.options.pricer.as_ref(),
            now,
            Instant::now().into_std(),
        );
        if let Some(limits) = effects.rate_limits {
            self.send(RunnerEvent::RateLimits(limits));
        }
        if effects.stop {
            let _ = live.commands.send(Command::Stop);
        }
        let speed = live.run.speed_changed();
        let turn = effects.turn_changed.then(|| turn_json(&live.run.turn));
        let waiting_changed = effects.waiting_changed;
        // A changed turn carries its speed.
        if turn.is_none()
            && let Some(speed) = speed
        {
            self.send_speed(id, &live.run, speed);
        }
        if let Some(session) = state.sessions.get_mut(id) {
            if effects.turn_changed {
                session.updated_at = now;
            }
            if effects.started {
                let first = !session.started;
                session.started = true;
                if let Some(conversation) = effects.conversation {
                    session.session_id = conversation;
                }
                if effects.model_in_use.is_some() {
                    session.model_in_use = effects.model_in_use;
                }
                // Saved at once: were the app to end now, the next run must resume.
                if first {
                    self.save(session, Some(&turn_json(&live.run.turn)));
                    self.send(RunnerEvent::Session(session.summary(true)));
                }
            }
        }
        if let Some(turn) = turn {
            self.send(RunnerEvent::Turn {
                id: id.to_string(),
                turn,
            });
        }
        // Whoever lists sessions says what they wait for.
        if waiting_changed && let Some(session) = state.sessions.get(id) {
            self.send(RunnerEvent::Session(session.summary(true)));
        }
        effects.close_input
    }

    fn deadline(&self, id: &str) -> Option<Instant> {
        let state = self.lock();
        state.live.get(id)?.run.deadline().map(Instant::from_std)
    }

    /// The lines to write, and whether the input is then to be closed.
    fn on_time(&self, id: &str) -> (Vec<String>, bool) {
        let mut state = self.lock();
        let now = Instant::now().into_std();
        let Some(live) = state.live.get_mut(id) else {
            return (Vec::new(), false);
        };
        let close = live.run.on_time(now);
        let lines = live.run.take_stops();
        if let Some(speed) = live.run.speed_changed() {
            self.send_speed(id, &live.run, speed);
        }
        (lines, close)
    }

    fn send_speed(&self, id: &str, run: &Run, speed: Option<Speed>) {
        self.send(RunnerEvent::Speed {
            id: id.to_string(),
            turn_id: run.turn.id.clone(),
            speed,
        });
    }

    fn stopping(&self, id: &str) -> bool {
        self.lock()
            .live
            .get(id)
            .is_none_or(|live| live.run.stopping)
    }

    /// Ends the running turn. A refusal comes first, then the app's end, then a stop.
    fn finish(&self, id: &str, ended: Ended) {
        let mut guard = self.lock();
        let state = &mut *guard;
        let Some(live) = state.live.remove(id) else {
            return;
        };
        let closing = state.closing;
        let ended = match ended {
            Ended::Refused(why) => Ended::Refused(why),
            _ if closing => Ended::Closing,
            _ if live.run.stopping => Ended::Stopped,
            other => other,
        };
        let quiet = matches!(ended, Ended::Closing);
        let now = now_ms();
        let (turn, report) = live
            .run
            .finish(ended, live.before, now, Instant::now().into_std());
        let score = turn.total_score.unwrap_or(live.before);
        let turn = turn_json(&turn);
        let session = state.sessions.get_mut(id).map(|session| {
            session.unheard =
                (quiet && report.status == TurnStatus::Done).then(|| session::Unheard {
                    text: report.text.clone(),
                    denials: report.denials.clone(),
                });
            session.turns.push(turn.clone());
            session.updated_at = now;
            session.score = Some(score);
            self.save(session, None);
            session.summary(false)
        });
        self.send(RunnerEvent::Turn {
            id: id.to_string(),
            turn,
        });
        if let Some(summary) = session {
            self.send(RunnerEvent::Session(summary));
        }
        if !quiet {
            self.send(RunnerEvent::Finished {
                id: id.to_string(),
                report,
                score,
            });
        }
        self.running.send_replace(state.live.len());
    }
}

struct Start {
    command: launch::Command,
    cwd: PathBuf,
    env: Env,
    prompt: String,
    /// Closes the input once the prompt is written.
    close_input: bool,
}

/// One turn's process, from the check before it to its end.
async fn drive(
    inner: Arc<Inner>,
    id: String,
    check: Option<(Preflight, PreflightRequest)>,
    start: Start,
    mut commands: mpsc::UnboundedReceiver<Command>,
) {
    if let Some((check, request)) = check {
        let refusal = check(request).await.unwrap_or_else(|error| {
            tracing::warn!("the check before a Claude Code turn failed: {error:#}");
            Some(CHECK_FAILED.to_string())
        });
        if let Some(refusal) = refusal {
            return inner.finish(&id, Ended::Refused(refusal));
        }
    }
    if inner.stopping(&id) {
        return inner.finish(&id, Ended::Stopped);
    }
    let mut process = match Process::spawn(start.command, &start.cwd, start.env) {
        Ok(process) => process,
        Err(error) => return inner.finish(&id, Ended::NotStarted(error.to_string())),
    };
    let write = |process: &Process, line: String| {
        if let Some(input) = &process.input {
            let _ = input.send(line);
        }
    };
    write(&process, start.prompt);
    if start.close_input {
        process.input = None;
    }
    let mut output_open = true;
    let mut exit = None;
    let mut drained_by: Option<Instant> = None;
    let mut kill_at: Option<Instant> = None;
    while output_open || exit.is_none() {
        let next = [inner.deadline(&id), drained_by, kill_at]
            .into_iter()
            .flatten()
            .min();
        tokio::select! {
            line = process.output.recv(), if output_open => match line {
                Some(line) => {
                    if inner.on_line(&id, &line) {
                        process.input = None;
                    }
                }
                None => output_open = false,
            },
            status = process.child.wait(), if exit.is_none() => {
                exit = Some(status.ok().and_then(|status| status.code()));
                kill_at = None;
                drained_by = Some(Instant::now() + DRAIN);
            }
            Some(command) = commands.recv() => match command {
                Command::Write(line) => write(&process, line),
                Command::Stop => {
                    if exit.is_none() && kill_at.is_none() {
                        process.kill_tree();
                        kill_at = Some(Instant::now() + KILL_WAIT);
                    }
                }
            },
            _ = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {
                let now = Instant::now();
                if kill_at.is_some_and(|at| at <= now) {
                    kill_at = None;
                    let _ = process.child.start_kill();
                }
                if drained_by.is_some_and(|at| at <= now) {
                    break;
                }
                let (lines, close) = inner.on_time(&id);
                for line in lines {
                    write(&process, line);
                }
                if close {
                    process.input = None;
                }
            }
        }
    }
    let stderr = process.stderr().await;
    let code = exit.flatten();
    inner.finish(&id, Ended::Exited { code, stderr });
}
