//! Task presets, 子に委託 and 独立レビュー (the old server/task-presets.js): the user starts one
//! from a task (the parent). The parent writes a short brief; a worker, a new ordinary task
//! or Claude Code without a terminal, carries it out; the app runs the command the user
//! typed, shows what changed in the folder, and returns the report to the parent.
//!
//! One lock guards the runs. It is held briefly and never while calling Tasks, Codex,
//! Claude Code or the teams: they ask the presets from inside their own calls. What they
//! report is only queued here, and each run takes one step at a time.

mod actions;
mod delivery;
mod finish;
pub mod git;
mod guard;
mod handoff;
mod lifecycle;
pub mod model;
pub mod protocol;
mod source;
pub mod verify;
mod worker;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use ad_claude::agy_tasks::Event as AgyEvent;
use ad_claude::headless::{Runner as ClaudeRunner, RunnerEvent, RunnerOptions, Waits};
use ad_claude::manager::Summary as TerminalSummary;
use ad_codex::runner::Event as CodexEvent;
use ad_core::CancellationToken;
use anyhow::{Context as _, anyhow};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::app::App;
use crate::backend::Backend;
use crate::claude::ClaudeOptions;
use crate::config::AppPaths;
use crate::gp::AppSlot;
use crate::tasks::model::{Thread, TurnStatus};
use crate::tasks::owner::{self, Heard, TurnEnded, TurnPolicy};

pub(crate) use guard::{same_folder, workspaces_overlap};
pub use lifecycle::StartRequest;
use lifecycle::WorkerEnd;
pub(crate) use lifecycle::{validate_model, worker_levels};
use model::{Phase, Run, Source, SourceKind, WorkerKind};

const NOT_FOUND: &str = "委託が見つかりません";
const STOPPED: &str = "委託は停止されました";
const CLOSING: &str = "アプリを終了しています";
const INTERRUPTED: &str = "アプリの終了により中断されました。自動では再開しません。";
const DELIVERY_INTERRUPTED: &str = "自動返送できませんでした: アプリの終了により中断されました";
const SOURCE_EXITED: &str = "元のClaude Codeが終了したため、担当を起動しません。";
const STATE_FILE: &str = "state.json";

tokio::task_local! {
    /// The run whose own message is on its way to a task: the guard lets that one through.
    static ACTING: String;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The programs started here (git, the check, taskkill) open no console window.
pub(crate) fn no_window(command: &mut tokio::process::Command) {
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    #[cfg(not(windows))]
    let _ = command;
}

/// What the Claude Code tasks report of one that may be a parent.
pub enum TerminalSignal {
    /// `failed`: on an API error.
    TurnFinished {
        id: String,
        failed: bool,
    },
    /// Claude Code took a prompt; `marks` name the runs whose request it carries.
    Submitted {
        id: String,
        marks: Vec<String>,
    },
    Changed(Box<TerminalSummary>),
    Removed(String),
}

enum Signal {
    Task(Box<TurnEnded>),
    TaskRemoved(String),
    Codex(CodexEvent),
    Agy(AgyEvent),
    Terminal(TerminalSignal),
}

#[derive(Default)]
struct State {
    runs: Vec<Run>,
    handoffs: HashMap<String, handoff::Waiting>,
    /// Saved runs this version cannot read, kept so that saving loses nothing.
    unread: Vec<Value>,
    /// `kind:id` of the parents whose goal waits for the user: once a run was started from
    /// a task, its goal goes on only after the user writes to it.
    held: BTreeSet<String>,
    /// One step of a run at a time.
    lanes: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// One delivery of a run at a time.
    deliveries: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// The check of a run, to stop it.
    verifying: HashMap<String, CancellationToken>,
    closing: bool,
}

impl State {
    fn run(&self, id: &str) -> Option<&Run> {
        self.runs.iter().find(|run| run.id == id)
    }

    fn run_mut(&mut self, id: &str) -> Option<&mut Run> {
        self.runs.iter_mut().find(|run| run.id == id)
    }
}

fn source_key(source: &Source) -> String {
    let kind = match source.kind {
        SourceKind::Thread => "thread",
        SourceKind::Terminal => "terminal",
        SourceKind::Codex => "codex",
        SourceKind::Agy => "agy",
    };
    format!("{kind}:{}", source.id)
}

pub struct Presets {
    me: Weak<Presets>,
    /// `<data folder>/task-presets`.
    dir: PathBuf,
    app: AppSlot,
    /// Claude Code workers: apart from every other run without a terminal.
    claude: ClaudeRunner,
    state: Mutex<State>,
    /// Orders the writes of `state.json`.
    saving: tokio::sync::Mutex<()>,
    /// Orders the frames, so that an older state never arrives after a newer one.
    publishing: Mutex<()>,
    /// One start or resume at a time: each looks at the folder and then takes it.
    claiming: tokio::sync::Mutex<()>,
    checkpoints: git::Checkpoints,
    signals: mpsc::UnboundedSender<Signal>,
    inbox: Mutex<Option<mpsc::UnboundedReceiver<Signal>>>,
    claude_events: Mutex<Option<mpsc::UnboundedReceiver<RunnerEvent>>>,
    stopping: CancellationToken,
    recovery: OnceLock<String>,
}

/// The saved runs; a damaged file is moved aside.
fn read_saved(file: &std::path::Path) -> anyhow::Result<(Value, Option<String>)> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Value::Null, None));
        }
        Err(error) => return Err(error).context("task-presets/state.json を読めません"),
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok((value, None)),
        Err(error) => {
            let aside = file.with_extension(format!("broken-{}.json", crate::teams::now_ms()));
            std::fs::rename(file, &aside).context("壊れた委託の記録を退避できません")?;
            tracing::warn!("the preset runs cannot be read and were moved aside: {error}");
            let message = format!(
                "委託・レビューの記録が壊れていたため {} に退避しました。",
                aside.display()
            );
            Ok((Value::Null, Some(message)))
        }
    }
}

/// The saved state as this app starts: nothing goes on by itself after a restart.
fn restore(saved: &Value) -> State {
    let mut state = State::default();
    for entry in saved["runs"].as_array().into_iter().flatten() {
        match serde_json::from_value::<Run>(entry.clone()) {
            Ok(mut run) => {
                if run.phase.active() {
                    run.phase = Phase::NeedsAttention;
                    run.error = Some(INTERRUPTED.into());
                }
                if std::mem::take(&mut run.delivery_waiting) {
                    run.delivery_error = Some(DELIVERY_INTERRUPTED.into());
                }
                state.runs.push(run);
            }
            Err(error) => {
                tracing::warn!("a saved preset run cannot be read: {error}");
                state.unread.push(entry.clone());
            }
        }
    }
    state.held = saved["held"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|key| key.as_str().map(str::to_string))
        .collect();
    state
}

impl Presets {
    /// Reads the saved runs and Claude workers. Must be called inside a Tokio runtime.
    pub fn load(
        paths: &AppPaths,
        app: AppSlot,
        claude: &ClaudeOptions,
        backend: Arc<Backend>,
        auth: &Arc<ad_claude::auth::Auth>,
    ) -> anyhow::Result<Arc<Presets>> {
        let (claude, claude_events) = ClaudeRunner::load(RunnerOptions {
            dir: paths.home.join("task-preset-agents"),
            environment: claude.environment.clone(),
            find_claude: claude.find_claude.clone(),
            find_agy: claude.find_agy.clone(),
            pricer: crate::claude::prices(backend),
            // A turn runs only on a sign-in the user agreed to.
            preflight: Some(auth.preflight()),
            waits: Waits::default(),
        })
        .context("委託の担当の記録を開けません")?;
        let dir = paths.home.join("task-presets");
        let (saved, recovery) = read_saved(&dir.join(STATE_FILE))?;
        let state = restore(&saved);
        let (signals, inbox) = mpsc::unbounded_channel();
        let presets = Arc::new_cyclic(|me| Presets {
            me: me.clone(),
            checkpoints: git::Checkpoints::new(dir.join("snapshots")),
            dir,
            app,
            claude,
            state: Mutex::new(state),
            saving: tokio::sync::Mutex::new(()),
            publishing: Mutex::new(()),
            claiming: tokio::sync::Mutex::new(()),
            signals,
            inbox: Mutex::new(Some(inbox)),
            claude_events: Mutex::new(Some(claude_events)),
            stopping: CancellationToken::new(),
            recovery: OnceLock::new(),
        });
        if let Some(message) = recovery {
            let _ = presets.recovery.set(message);
        }
        Ok(presets)
    }

    /// Takes what the tasks report. Needs the App.
    pub fn start(self: &Arc<Self>) {
        let inbox = lock(&self.inbox).take();
        let claude = lock(&self.claude_events).take();
        let (Some(mut inbox), Some(mut claude)) = (inbox, claude) else {
            return;
        };
        let presets = Arc::downgrade(self);
        let stopping = self.stopping.clone();
        tokio::spawn(async move {
            loop {
                enum Next {
                    Signal(Signal),
                    Claude(RunnerEvent),
                }
                let next = tokio::select! {
                    _ = stopping.cancelled() => return,
                    Some(signal) = inbox.recv() => Next::Signal(signal),
                    Some(event) = claude.recv() => Next::Claude(event),
                };
                let Some(presets) = presets.upgrade() else {
                    return;
                };
                match next {
                    Next::Signal(signal) => presets.on_signal(signal),
                    Next::Claude(event) => presets.on_claude(event),
                }
            }
        });
    }

    fn app(&self) -> anyhow::Result<Arc<App>> {
        self.app
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| anyhow!(CLOSING))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub fn recovery(&self) -> Option<&str> {
        self.recovery.get().map(String::as_str)
    }

    pub fn busy(&self) -> bool {
        if self.claude.busy() {
            return true;
        }
        let state = self.lock();
        !state.handoffs.is_empty() || state.runs.iter().any(|run| run.phase.active())
    }

    /// `taskPresets` of the hello frame.
    pub fn list(&self) -> Vec<Value> {
        self.lock().runs.iter().map(Run::summary).collect()
    }

    fn get_run(&self, id: &str) -> Option<Run> {
        self.lock().run(id).cloned()
    }

    fn require(&self, id: &str) -> anyhow::Result<Run> {
        self.get_run(id).context(NOT_FOUND)
    }

    fn edit<T>(&self, id: &str, change: impl FnOnce(&mut Run) -> T) -> Option<T> {
        self.lock().run_mut(id).map(change)
    }

    /// Refuses to go on with a run that was stopped meanwhile, or when the app ends.
    fn assert_live(&self, id: &str) -> anyhow::Result<()> {
        let state = self.lock();
        let live = state
            .run(id)
            .is_some_and(|run| !run.cancelled && run.phase.active());
        if state.closing || !live {
            anyhow::bail!(STOPPED);
        }
        Ok(())
    }

    /// Writes all runs; tells the windows of `changed`.
    async fn save(&self, changed: Option<&str>) -> anyhow::Result<()> {
        if let Some(id) = changed {
            self.edit(id, |run| run.updated_at = crate::teams::now_ms());
        }
        let written = {
            let _order = self.saving.lock().await;
            let bytes = {
                let state = self.lock();
                let runs: Vec<Value> = state
                    .runs
                    .iter()
                    .map(|run| serde_json::to_value(run).unwrap_or_default())
                    .chain(state.unread.iter().cloned())
                    .collect();
                serde_json::to_vec_pretty(
                    &json!({ "version": 1, "runs": runs, "held": state.held }),
                )?
            };
            let file = self.dir.join(STATE_FILE);
            tokio::task::spawn_blocking(move || {
                if let Some(folder) = file.parent() {
                    std::fs::create_dir_all(folder)?;
                }
                crate::tasks::store::write_atomic(&file, &bytes)
            })
            .await
            .context("a file task stopped")?
        };
        // Shown even when it could not be saved: the run did change.
        if let Some(id) = changed {
            self.publish(id);
        }
        written.context("委託の記録を保存できませんでした")
    }

    /// Saves without waiting.
    fn save_soon(&self, changed: Option<String>) {
        let Some(presets) = self.me.upgrade() else {
            return;
        };
        tokio::spawn(async move {
            if let Err(error) = presets.save(changed.as_deref()).await {
                tracing::warn!("{error:#}");
            }
        });
    }

    /// The `taskPreset` frame.
    fn publish(&self, id: &str) {
        let Ok(app) = self.app() else { return };
        let _order = lock(&self.publishing);
        let summary = self.lock().run(id).map(Run::summary);
        if let Some(run) = summary {
            app.hub.broadcast("taskPreset", json!({ "run": run }));
        }
    }

    fn lane(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.lock().lanes.entry(id.to_string()).or_default().clone()
    }

    /// The next step of a run, after the one before it. A step that fails leaves the run
    /// waiting for the user, unless it was stopped.
    fn step<F, Fut>(self: &Arc<Self>, id: &str, work: F)
    where
        F: FnOnce(Arc<Presets>, String) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let lane = self.lane(id);
        let presets = self.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            let _turn = lane.lock_owned().await;
            if let Err(error) = work(presets.clone(), id.clone()).await {
                presets.needs_attention(&id, &error).await;
            }
        });
    }

    async fn needs_attention(&self, id: &str, error: &anyhow::Error) {
        let changed = self.edit(id, |run| {
            let keep = run.cancelled;
            if !keep {
                run.phase = Phase::NeedsAttention;
                run.error = Some(format!("{error:#}"));
            }
            !keep
        });
        if changed == Some(true)
            && let Err(error) = self.save(Some(id)).await
        {
            tracing::warn!("{error:#}");
        }
    }

    fn runs_where(&self, found: impl Fn(&Run) -> bool) -> Vec<String> {
        self.lock()
            .runs
            .iter()
            .filter(|run| found(run))
            .map(|run| run.id.clone())
            .collect()
    }

    /// A task ended a turn, as a parent (it wrote the brief) or as a worker.
    fn parent_turn_ended(self: &Arc<Self>, kind: SourceKind, task: &str, failed: bool) {
        self.finish_handoff(kind, task, failed);
        let waiting = self.runs_where(|run| {
            run.phase == Phase::Preparing && run.source.kind == kind && run.source.id == task
        });
        for id in waiting {
            self.step(&id, move |presets, id| async move {
                presets.parent_finished(&id, failed).await
            });
        }
        self.retry_delivery(kind, task);
    }

    fn worker_turn_ended(self: &Arc<Self>, kind: WorkerKind, task: &str, end: WorkerEnd) {
        let working = self.runs_where(|run| {
            run.phase == Phase::Running
                && run
                    .worker
                    .as_ref()
                    .is_some_and(|worker| worker.kind == kind && worker.id == task)
        });
        for id in working {
            let end = end.clone();
            self.step(&id, move |presets, id| async move {
                presets.worker_finished(&id, end).await
            });
        }
    }

    fn on_signal(self: &Arc<Self>, signal: Signal) {
        match signal {
            // A turn the app's end cut off is stopped by the shutdown itself.
            Signal::Task(ended) if ended.closing => {}
            Signal::Task(ended) => {
                let failed = ended.status != TurnStatus::Done;
                self.worker_turn_ended(
                    WorkerKind::Thread,
                    &ended.thread_id,
                    WorkerEnd {
                        done: !failed,
                        text: ended.answer.clone(),
                        error: ended.error.clone(),
                        denied: false,
                        // A turn with no price is unpriced, never free.
                        score: Some(lifecycle::Score::Turn(ended.score.clone().unwrap_or_else(
                            || json!({ "points": 0, "priced": 0, "unpriced": 1 }),
                        ))),
                    },
                );
                self.parent_turn_ended(SourceKind::Thread, &ended.thread_id, failed);
            }
            Signal::TaskRemoved(id) => self.source_removed(SourceKind::Thread, &id),
            Signal::Codex(CodexEvent::Finished { task_id, status }) => {
                self.parent_turn_ended(SourceKind::Codex, &task_id, status != "done");
            }
            Signal::Codex(CodexEvent::Removed(id)) => {
                self.source_removed(SourceKind::Codex, &id);
            }
            Signal::Codex(_) => {}
            Signal::Agy(AgyEvent::Finished {
                task_id, status, ..
            }) => {
                self.parent_turn_ended(SourceKind::Agy, &task_id, status != "done");
            }
            Signal::Agy(AgyEvent::Removed(id)) => self.source_removed(SourceKind::Agy, &id),
            Signal::Agy(_) => {}
            Signal::Terminal(TerminalSignal::TurnFinished { id, failed }) => {
                self.parent_turn_ended(SourceKind::Terminal, &id, failed);
            }
            Signal::Terminal(TerminalSignal::Submitted { id, marks }) => {
                self.terminal_submitted(&id, &marks);
            }
            Signal::Terminal(TerminalSignal::Changed(task)) => self.terminal_changed(&task),
            Signal::Terminal(TerminalSignal::Removed(id)) => {
                self.source_removed(SourceKind::Terminal, &id);
            }
        }
    }

    fn terminal_submitted(&self, task: &str, marks: &[String]) {
        if let Some(waiting) = self.lock().handoffs.get_mut(&format!("terminal:{task}")) {
            waiting.submitted = marks.contains(&waiting.id);
        }
        let carried = self.runs_where(|run| {
            run.phase == Phase::Preparing
                && run.source.kind == SourceKind::Terminal
                && run.source.id == task
                && !run.submitted
                && marks.contains(&run.id)
        });
        for id in carried {
            self.edit(&id, |run| run.submitted = true);
            self.save_soon(None);
        }
    }

    fn terminal_changed(self: &Arc<Self>, task: &TerminalSummary) {
        use ad_claude::hooks::Activity;
        use ad_claude::manager::RunState;
        if task.state == RunState::Running && task.activity == Activity::Idle {
            // Esc returns to idle without a Stop hook. Ignore idle events from
            // before this prompt; a successful Stop was already reported first.
            if let Some(wait) = self
                .lock()
                .handoffs
                .get_mut(&format!("terminal:{}", task.id))
                && wait.submitted
            {
                wait.finish(true);
            }
            self.retry_delivery(SourceKind::Terminal, &task.id);
        }
        if task.state != RunState::Exited {
            return;
        }
        self.finish_handoff(SourceKind::Terminal, &task.id, true);
        let waiting = self.runs_where(|run| {
            run.phase == Phase::Preparing
                && run.source.kind == SourceKind::Terminal
                && run.source.id == task.id
        });
        for id in waiting {
            self.step(&id, |presets, id| async move {
                let preparing = presets
                    .get_run(&id)
                    .is_some_and(|run| run.phase == Phase::Preparing);
                match preparing {
                    true => Err(anyhow!(SOURCE_EXITED)),
                    false => Ok(()),
                }
            });
        }
    }

    fn on_claude(self: &Arc<Self>, event: RunnerEvent) {
        match event {
            RunnerEvent::Turn { id, turn } => {
                if let Some(app) = self.app().ok().filter(|app| app.hub.watched(&id)) {
                    app.hub
                        .broadcast("agentTurn", json!({ "id": id, "turn": turn }));
                }
            }
            RunnerEvent::Finished { id, report, score } => {
                let done = report.status == ad_claude::transcript::TurnStatus::Done;
                self.worker_turn_ended(
                    WorkerKind::Claude,
                    &id,
                    WorkerEnd {
                        done,
                        text: report.text,
                        error: report.error,
                        denied: !report.denials.is_empty(),
                        score: serde_json::to_value(score)
                            .ok()
                            .map(lifecycle::Score::Total),
                    },
                );
            }
            RunnerEvent::RateLimits(limits) => {
                if let Ok(app) = self.app() {
                    app.ops.usage.claude_limits_reading(&limits);
                }
            }
            RunnerEvent::Session(_) | RunnerEvent::Speed { .. } | RunnerEvent::Removed { .. } => {}
        }
    }

    /// What Codex reports. ad-codex calls this while it holds its own state: only queued.
    pub fn codex_event(&self, event: &CodexEvent) {
        if matches!(event, CodexEvent::Finished { .. } | CodexEvent::Removed(_)) {
            let _ = self.signals.send(Signal::Codex(event.clone()));
        }
    }

    /// What an AGY task reports, from the runner's sink: only queued, as Codex's are.
    pub fn agy_event(&self, event: &AgyEvent) {
        if matches!(event, AgyEvent::Finished { .. } | AgyEvent::Removed(_)) {
            let _ = self.signals.send(Signal::Agy(event.clone()));
        }
    }

    /// What the Claude Code tasks report; only queued.
    pub fn terminal_event(&self, signal: TerminalSignal) {
        let _ = self.signals.send(Signal::Terminal(signal));
    }

    /// Stops every run (the app is closing).
    pub async fn shutdown(self: &Arc<Self>) {
        let active = {
            let mut state = self.lock();
            state.closing = true;
            state.handoffs.clear();
            for cancel in state.verifying.values() {
                cancel.cancel();
            }
            state
                .runs
                .iter()
                .filter(|run| run.phase.active())
                .map(|run| run.id.clone())
                .collect::<Vec<_>>()
        };
        let stops = active.iter().map(|id| async move {
            if let Err(error) = self.stop(id).await {
                tracing::warn!("cannot stop a preset run: {error:#}");
            }
        });
        futures::future::join_all(stops).await;
        self.stopping.cancel();
        self.claude.shutdown().await;
        if let Err(error) = self.save(None).await {
            tracing::warn!("{error:#}");
        }
    }
}

impl owner::Owner for Presets {
    fn guard(&self, thread: &Thread) -> anyhow::Result<()> {
        self.guard_thread(thread)
    }

    fn policy(&self, thread: &Thread) -> Option<TurnPolicy> {
        worker::policy(thread)
    }

    fn goal_parked(&self, thread_id: &str) -> bool {
        let state = self.lock();
        let key = format!("thread:{thread_id}");
        state.held.contains(&key) || state.handoffs.contains_key(&key)
    }

    fn heard(&self, heard: Heard) {
        match heard {
            // At once, so that the turn the message starts finds the goal free.
            Heard::UserWrote { thread_id } => {
                if self.lock().held.remove(&format!("thread:{thread_id}")) {
                    self.save_soon(None);
                }
            }
            Heard::Finished(ended) => {
                let _ = self.signals.send(Signal::Task(ended));
            }
            Heard::Removed { thread_id } => {
                let _ = self.signals.send(Signal::TaskRemoved(thread_id));
            }
            Heard::ApprovalOpened { .. } | Heard::ApprovalsChanged { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_goes_on_by_itself_after_a_restart() {
        let saved = json!({ "version": 1, "held": ["thread:p"], "runs": [
            { "id": "a", "source": { "kind": "thread", "id": "p" }, "kind": "delegate",
              "workspace": "w", "model": "m", "permissionMode": "workspace-write",
              "phase": "verifying" },
            { "id": "b", "source": { "kind": "codex", "id": "c" }, "kind": "review",
              "workspace": "w", "model": "m", "permissionMode": "read-only",
              "phase": "completed", "deliveryWaiting": true },
            { "id": "from a later version", "phase": "dreaming" },
        ] });
        let state = restore(&saved);
        assert_eq!(state.runs[0].phase, Phase::NeedsAttention);
        assert_eq!(state.runs[0].error.as_deref(), Some(INTERRUPTED));
        assert_eq!(state.runs[1].phase, Phase::Completed);
        assert!(!state.runs[1].delivery_waiting);
        assert_eq!(
            state.runs[1].delivery_error.as_deref(),
            Some(DELIVERY_INTERRUPTED)
        );
        assert_eq!(state.unread.len(), 1);
        assert!(state.held.contains("thread:p"));
    }
}
