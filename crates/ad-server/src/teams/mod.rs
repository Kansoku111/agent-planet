//! Agent teams (TM; the old teams.js): a leader that splits work between child agents.
//!
//! The leader is an ordinary task, a Codex task, an AGY task or Claude Code in its terminal;
//! its children are ordinary tasks, Claude Code or Antigravity runs without a terminal, or
//! Codex tasks. The
//! leader steers them through the `agent-team` tools ([`tools`]); their reports come back
//! to its conversation by themselves ([`deliver`], and [`terminal`] for a terminal).
//!
//! One std lock guards the teams and is held only for short changes: nothing of Tasks,
//! Codex or Claude Code is called while it is held. What awaits checks again afterwards,
//! as the team or child may be gone, or the user may have stopped everything meanwhile
//! ([`Team::stop_version`](model::Team)). What the runners report is queued and handled by
//! one task, in order.

mod approvals;
mod children;
mod deliver;
mod events;
mod fallback;
pub mod model;
pub mod prompts;
mod report;
mod resume;
mod terminal;
mod tools;
mod user;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use ad_claude::agy_tasks::Event as AgyEvent;
use ad_claude::headless::{Runner as ClaudeRunner, RunnerEvent, RunnerOptions, Waits};
use ad_claude::manager::RunState;
use ad_codex::runner::Event as CodexEvent;
use anyhow::{Context as _, anyhow};
use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;

use crate::app::App;
use crate::backend::Backend;
use crate::claude::ClaudeOptions;
use crate::config::AppPaths;
use crate::gp::AppSlot;
use crate::tasks::model::Thread;
use crate::tasks::owner::{self, Heard};
use model::{Child, ChildKind, LeaderKind, QueueItem, Team};

pub(crate) use fallback::workflow_effort;
pub use terminal::TerminalReport;
pub(crate) use tools::{effort_supported, levels_in};
pub use user::{CreateRequest, LeaderChange};

const TEAMS_FILE: &str = "teams.json";
/// The providers' keys of teams saved before they were removed (OpenScale).
const RETIRED: [&str; 1] = [ad_config::settings::RETIRED_PROVIDERS[0].0];
const NOT_FOUND: &str = "チームが見つかりません";
const RETIRED_ECO: &str = "エコモードは廃止しました。記録の閲覧と削除だけできます";
const SWITCHED_AWAY: &str = "このリーダーは切り替え済みです。現在のリーダーを開いてください";

/// How long the pauses of a team's work are. The old app's values; tests shorten them.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// While other children still work, how long the oldest waiting report holds for
    /// theirs (batchReports).
    pub gather: Duration,
    /// How long after a passing failure a child goes on by itself.
    pub resume_delay: Duration,
    /// How long a child's approval waits for the leader before the user hears of it.
    pub approval_wait: Duration,
    /// How long the user must have stopped typing before a report is typed into a
    /// terminal leader.
    pub typing_quiet: Duration,
    /// How long after one was typed the leader should have started on it; then Enter is
    /// pressed once more, and it gets `delivery_give_up` before the report is taken back.
    pub delivery_check: Duration,
    pub delivery_give_up: Duration,
    /// A terminal leader busy this long has its conversation checked, as a turn can end
    /// without its Stop hook; `settle_quiet` is how long the conversation must be still.
    pub leader_settle: Duration,
    pub settle_quiet: Duration,
    /// The wait before looking again at a terminal leader not ready for a message.
    pub retry: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            gather: Duration::from_secs(30),
            resume_delay: Duration::from_secs(60),
            approval_wait: Duration::from_secs(840),
            typing_quiet: Duration::from_secs(4),
            delivery_check: Duration::from_secs(20),
            delivery_give_up: Duration::from_secs(120),
            leader_settle: Duration::from_secs(60),
            settle_quiet: Duration::from_secs(30),
            retry: Duration::from_secs(1),
        }
    }
}

/// Reports being handed to the leader.
struct Delivery {
    items: Vec<QueueItem>,
    /// Tells this delivery from a later one of the same team.
    number: u64,
    /// For a terminal leader: when typing began (milliseconds since the epoch), whether
    /// it went in, and whether Enter was pressed once more.
    since: i64,
    sent: bool,
    entered: bool,
}

/// A child's call waiting for the leader (or the user) to allow it.
#[derive(Clone, Debug)]
struct Approval {
    id: String,
    team_id: String,
    child_id: String,
    task_id: String,
    request_id: String,
    /// The call in one line, for titles and notices.
    tool: String,
    /// The call whole, for whoever decides it.
    call: String,
    at: u64,
    asked: Asked,
}

/// Whose call waits, which tells how to answer it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Asked {
    /// A call of a child on Agent Planet's own agent.
    Call,
    /// A command or file change of a Codex child.
    CodexCall,
}

#[derive(Default)]
struct State {
    teams: Vec<Team>,
    /// Saved entries this version cannot read, written back as they were.
    unread: Vec<Value>,
    delivering: HashMap<String, Delivery>,
    next_delivery: u64,
    approvals: Vec<Approval>,
    timers: HashMap<String, (u64, AbortHandle)>,
    next_timer: u64,
    /// Children the user's "stop all" is stopping.
    user_stopped: HashSet<String>,
    removing_children: HashSet<String>,
    /// Leaders that asked to go on with goal rounds while children work.
    working_leaders: HashSet<String>,
    /// Teams whose leader is being switched.
    switching: HashSet<String>,
    /// The tool server each Codex leader was given since the app started.
    codex_mounts: HashMap<String, String>,
    /// The image servers given to children, by child ID.
    child_grants: HashMap<String, String>,
    /// The worker servers given to Claude children of custom models, by child ID.
    worker_grants: HashMap<String, String>,
    /// Which team (or none) each shown Claude sign-in was for.
    challenges: HashMap<String, Option<String>>,
}

impl State {
    fn team(&self, id: &str) -> Option<&Team> {
        self.teams.iter().find(|team| team.id == id)
    }

    fn team_mut(&mut self, id: &str) -> Option<&mut Team> {
        self.teams.iter_mut().find(|team| team.id == id)
    }

    fn child_mut(&mut self, team_id: &str, child_id: &str) -> Option<&mut Child> {
        self.team_mut(team_id)?.child_mut(child_id)
    }

    /// The team a task leads, or the team and child it works for.
    fn by_task(&self, task_id: &str) -> Option<(String, Option<String>)> {
        for team in &self.teams {
            if team.leader_id == task_id {
                return Some((team.id.clone(), None));
            }
            if let Some(child) = team
                .children
                .iter()
                .find(|child| child.task_id.as_deref() == Some(task_id))
            {
                return Some((team.id.clone(), Some(child.id.clone())));
            }
        }
        None
    }
}

/// What the teams heard, to handle one at a time.
enum Event {
    Task(Heard),
    Codex(CodexEvent),
    Agy(AgyEvent),
    Terminal(TerminalReport),
}

pub struct Teams {
    me: Weak<Teams>,
    home: PathBuf,
    file: PathBuf,
    app: AppSlot,
    /// Claude Code children: apart from every other run without a terminal.
    claude: ClaudeRunner,
    state: Mutex<State>,
    /// Orders the writes of `teams.json`.
    saving: tokio::sync::Mutex<()>,
    /// Orders the team frames, so that an older state never arrives after a newer one.
    publishing: Mutex<()>,
    /// One mount of a leader's tools at a time: a user's message and a report may both find
    /// a leader without them after a restart, and two grants would leave the task one that
    /// was revoked.
    pub(super) mounting: tokio::sync::Mutex<()>,
    events: mpsc::UnboundedSender<Event>,
    inbox: Mutex<Option<mpsc::UnboundedReceiver<Event>>>,
    claude_events: Mutex<Option<mpsc::UnboundedReceiver<RunnerEvent>>>,
    timing: Mutex<Timing>,
    stopping: CancellationToken,
    recovery: OnceLock<String>,
}

pub fn now_ms() -> u64 {
    crate::tasks::model::now_ms()
}

impl Teams {
    /// Reads the saved teams and Claude children. Must be called inside a Tokio runtime.
    /// Nothing runs until [`Teams::start`].
    pub fn load(
        paths: &AppPaths,
        app: AppSlot,
        claude: &ClaudeOptions,
        backend: Arc<Backend>,
        auth: &Arc<ad_claude::auth::Auth>,
    ) -> anyhow::Result<Arc<Teams>> {
        let (claude, claude_events) = ClaudeRunner::load(RunnerOptions {
            dir: paths.home.join("team-agents"),
            environment: claude.environment.clone(),
            find_claude: claude.find_claude.clone(),
            find_agy: claude.find_agy.clone(),
            pricer: crate::claude::prices(backend),
            // A turn runs only on a sign-in the user agreed to.
            preflight: Some(auth.preflight()),
            waits: Waits::default(),
        })
        .context("チームの子の記録を開けません")?;
        let file = paths.home.join(TEAMS_FILE);
        let (saved, recovery) = read_saved(&file)?;
        let (mut teams, unread) = model::restore(&saved);
        for team in &mut teams {
            if std::mem::take(&mut team.leader_fallback_pending) {
                team.leader_fallback_error = Some(
                    "切り替え中にアプリが終了しました。リーダーと作業状態を確認してください".into(),
                );
            }
        }
        let (events, inbox) = mpsc::unbounded_channel();
        let teams = Arc::new_cyclic(|me| Teams {
            me: me.clone(),
            home: paths.home.clone(),
            file,
            app,
            claude,
            state: Mutex::new(State {
                teams,
                unread,
                ..State::default()
            }),
            saving: tokio::sync::Mutex::new(()),
            publishing: Mutex::new(()),
            mounting: tokio::sync::Mutex::new(()),
            events,
            inbox: Mutex::new(Some(inbox)),
            claude_events: Mutex::new(Some(claude_events)),
            timing: Mutex::default(),
            stopping: CancellationToken::new(),
            recovery: OnceLock::new(),
        });
        if let Some(message) = recovery {
            let _ = teams.recovery.set(message);
        }
        Ok(teams)
    }

    /// Picks up after the app started: children whose work the restart cut off report
    /// it, and waiting reports go out. Needs the App, and Codex started.
    pub fn start(self: &Arc<Self>) {
        let inbox = lock(&self.inbox).take();
        let claude = lock(&self.claude_events).take();
        let (Some(mut inbox), Some(mut claude)) = (inbox, claude) else {
            return;
        };
        let teams = Arc::downgrade(self);
        let stopping = self.stopping.clone();
        tokio::spawn(async move {
            loop {
                enum Next {
                    Event(Event),
                    Claude(RunnerEvent),
                }
                let next = tokio::select! {
                    _ = stopping.cancelled() => return,
                    Some(event) = inbox.recv() => Next::Event(event),
                    Some(event) = claude.recv() => Next::Claude(event),
                };
                let Some(teams) = teams.upgrade() else {
                    return;
                };
                match next {
                    Next::Event(Event::Task(heard)) => teams.on_task(heard).await,
                    Next::Event(Event::Codex(event)) => teams.on_codex(event).await,
                    Next::Event(Event::Agy(event)) => teams.on_agy(event).await,
                    Next::Event(Event::Terminal(report)) => teams.on_terminal(report).await,
                    Next::Claude(event) => teams.on_claude(event).await,
                }
            }
        });
        let teams = self.clone();
        tokio::spawn(async move { teams.recover().await });
    }

    /// Children whose work an earlier run of the app cut off.
    async fn recover(self: Arc<Self>) {
        let ids: Vec<String> = self
            .lock()
            .teams
            .iter()
            .map(|team| team.id.clone())
            .collect();
        for id in ids {
            let Some(team) = self.team(&id) else { continue };
            if team.is_retired_eco() {
                continue;
            }
            for child in &team.children {
                if child.task_id.is_none() {
                    // There is no conversation to go on with, so the child is dropped.
                    if child.awaiting && !child.closed {
                        let text = format!(
                            "子「{}」の業務: {}\nAgent Planet が再起動したため、子の作業を始める前に止まりました。必要なら spawn で任せ直してください。",
                            child.name, child.title
                        );
                        self.report(&id, &child.id, "error", &text, deliver::Extra::no_task());
                    }
                    if let Some(team) = self.lock().team_mut(&id) {
                        team.children.retain(|entry| entry.id != child.id);
                    }
                    continue;
                }
                // An answer that was in when the app ended goes to the leader after all.
                if child.kind == ChildKind::Agent
                    && let Some(task) = &child.task_id
                    && let Some(event) = self.claude.take_unheard(task)
                {
                    self.on_claude(event).await;
                    continue;
                }
                if !child.awaiting || child.closed || self.child_busy(child) {
                    continue;
                }
                if let Some(entry) = self.lock().child_mut(&id, &child.id) {
                    entry.awaiting = false;
                    entry.resumed = false;
                }
                self.report(
                    &id,
                    &child.id,
                    "error",
                    "Agent Planet が再起動したため、作業が途中で止まりました。続けるなら send で「続けて」と送ってください（それまでの文脈は残っています）。",
                    deliver::Extra::default(),
                );
            }
            self.save().await;
            self.pump(&id);
        }
    }

    /// Called before anything stops: a turn the end of the app cuts off stays awaited,
    /// and the restart reports it.
    pub fn stop_hearing(&self) {
        self.stopping.cancel();
    }

    /// Stops the Claude children and saves.
    pub async fn shutdown(&self) {
        self.stop_hearing();
        let timers: Vec<AbortHandle> = self
            .lock()
            .timers
            .drain()
            .map(|(_, (_, timer))| timer)
            .collect();
        for timer in timers {
            timer.abort();
        }
        self.claude.shutdown().await;
        self.save().await;
    }

    pub fn set_timing(&self, timing: Timing) {
        *lock(&self.timing) = timing;
    }

    fn timing(&self) -> Timing {
        *lock(&self.timing)
    }

    /// A damaged teams file was moved aside when the app started.
    pub fn recovery(&self) -> Option<&str> {
        self.recovery.get().map(String::as_str)
    }

    /// Whether a Claude child runs or reports are on their way.
    pub fn busy(&self) -> bool {
        self.claude.busy() || !self.lock().delivering.is_empty()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn weak(&self) -> Weak<Teams> {
        self.me.clone()
    }

    fn app(&self) -> anyhow::Result<Arc<App>> {
        self.app
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| anyhow!("アプリを終了しています"))
    }

    fn closing(&self) -> bool {
        self.stopping.is_cancelled() || self.app().map_or(true, |app| app.tasks.closing())
    }

    /// A copy of one team.
    fn team(&self, id: &str) -> Option<Team> {
        self.lock().team(id).cloned()
    }

    fn require(&self, id: &str) -> anyhow::Result<Team> {
        self.team(id).context(NOT_FOUND)
    }

    // ------------------------------------------------------------- saving

    /// Writes `teams.json`. Reports being handed to the leader are saved at the head of
    /// its queue: if the app stops before the leader took them, they go out again.
    pub(crate) async fn save(&self) {
        if let Err(error) = self.write().await {
            tracing::warn!("cannot save the teams: {error:#}");
        }
    }

    async fn write(&self) -> anyhow::Result<()> {
        let _order = self.saving.lock().await;
        let bytes = {
            let state = self.lock();
            let mut teams: Vec<Value> = Vec::new();
            for team in &state.teams {
                let mut team = team.clone();
                if let Some(delivery) = state.delivering.get(&team.id) {
                    let mut handing: Vec<QueueItem> = delivery
                        .items
                        .iter()
                        .cloned()
                        .map(|mut item| {
                            item.resent = true;
                            item
                        })
                        .collect();
                    handing.append(&mut team.queue);
                    team.queue = handing;
                }
                teams.push(serde_json::to_value(team)?);
            }
            teams.extend(state.unread.iter().cloned());
            serde_json::to_vec(&json!({ "version": 1, "teams": teams }))?
        };
        let file = self.file.clone();
        tokio::task::spawn_blocking(move || crate::tasks::store::write_atomic(&file, &bytes))
            .await
            .context("a file task stopped")?
    }

    /// Saves without waiting.
    fn save_soon(self: &Arc<Self>) {
        let teams = self.clone();
        tokio::spawn(async move { teams.save().await });
    }

    // ------------------------------------------------------------- views

    /// The `teams` of the hello frame.
    pub fn list(&self) -> Vec<Value> {
        let ids: Vec<String> = self
            .lock()
            .teams
            .iter()
            .map(|team| team.id.clone())
            .collect();
        if ids.is_empty() {
            return Vec::new();
        }
        // Build the model catalog once for the whole list instead of per team (hello builds this
        // under the hub lock on every phone reconnect).
        let catalog = self
            .app()
            .map(|app| app.team_catalog())
            .unwrap_or(Value::Null);
        ids.iter()
            .filter_map(|id| self.summary_with_catalog(id, &catalog))
            .collect()
    }

    /// The team's own tasks, which run with the team's `toolMode`: a leader that is a task,
    /// and the children that are tasks. Claude Code and Codex members have their own tools.
    fn own_tasks(&self, team: &Team) -> Vec<String> {
        let leader = (team.leader_kind == LeaderKind::Thread && !team.leader_id.is_empty())
            .then(|| team.leader_id.clone());
        let children = team
            .children
            .iter()
            .filter(|child| child.kind == ChildKind::Thread)
            .filter_map(|child| child.task_id.clone());
        leader.into_iter().chain(children).collect()
    }

    /// One of the team's own tasks has a turn, or a child task is still being made (the old
    /// app's `toolModeBusy`, without the delivery).
    fn tasks_busy(&self, team: &Team) -> bool {
        let Ok(app) = self.app() else { return false };
        let making = team.children.iter().any(|child| {
            child.kind == ChildKind::Thread && child.task_id.is_none() && !child.closed
        });
        making || self.own_tasks(team).iter().any(|id| app.tasks.running(id))
    }

    /// The team's `toolMode` cannot change now.
    fn tool_mode_busy(&self, team: &Team) -> bool {
        self.lock().delivering.contains_key(&team.id) || self.tasks_busy(team)
    }

    /// `TeamSummary` in web/src/types.ts.
    pub fn summary(&self, id: &str) -> Option<Value> {
        let catalog = self
            .app()
            .map(|app| app.team_catalog())
            .unwrap_or(Value::Null);
        self.summary_with_catalog(id, &catalog)
    }

    fn summary_with_catalog(&self, id: &str, catalog: &Value) -> Option<Value> {
        self.capture_scores(id);
        let (team, delivering, approvals) = {
            let state = self.lock();
            let team = state.team(id)?.clone();
            let approvals: Vec<Approval> = state
                .approvals
                .iter()
                .filter(|approval| approval.team_id == id)
                .cloned()
                .collect();
            (team, state.delivering.contains_key(id), approvals)
        };
        let leader_stopped = team.leader_kind == LeaderKind::Terminal
            && !team.queue.is_empty()
            && self.app().is_ok_and(|app| {
                app.claude
                    .status(&team.leader_id)
                    .is_some_and(|status| status.state == RunState::Exited)
            });
        let delivery = if delivering {
            "delivering"
        } else if team.delivery_failed {
            "failed"
        } else if leader_stopped {
            "leader-stopped"
        } else if !team.queue.is_empty() {
            "waiting"
        } else {
            "idle"
        };
        let children: Vec<Value> = team
            .children
            .iter()
            .map(|child| self.child_summary(child, catalog))
            .collect();
        let mut summary = json!({
            "id": team.id,
            "workspace": team.workspace,
            "leaderId": team.leader_id,
            "leaderKind": team.leader_kind,
            "config": team.settings(),
            "toolModeBusy": delivering || self.tasks_busy(&team),
            "createdAt": team.created_at,
            "updatedAt": team.updated_at,
            "children": children,
            "score": add_scores(team.score_members.values()),
            "queue": team.queue.iter().map(|item| json!({
                "id": item.id, "childId": item.child_id, "kind": item.kind, "at": item.at,
            })).collect::<Vec<_>>(),
            "delivery": delivery,
            "approvals": approvals.iter().map(|approval| json!({
                "id": approval.id, "childId": approval.child_id, "tool": approval.tool,
                "call": approval.call, "at": approval.at,
            })).collect::<Vec<_>>(),
            "asks": team.asks.iter().filter(|ask| !ask.done).map(|ask| json!({
                "id": ask.id, "at": ask.at, "text": ask.text, "childId": ask.child_id,
            })).collect::<Vec<_>>(),
        });
        if team.shared_fallback_policy {
            summary["sharedFallbackPolicy"] = true.into();
            if let Some(routes) = &team.usage_fallback_routes {
                summary["usageFallbackRoutes"] = json!(routes);
            }
        }
        if team.leader_fallback_used {
            summary["leaderFallbackUsed"] = true.into();
        }
        if let Some(error) = &team.leader_fallback_error {
            summary["leaderFallbackError"] = error.as_str().into();
        }
        if team.is_retired_eco() {
            summary["retiredEco"] = true.into();
        }
        Some(summary)
    }

    /// Tells the windows how a team stands.
    fn emit(&self, id: &str) {
        let Ok(app) = self.app() else { return };
        let _order = lock(&self.publishing);
        if let Some(summary) = self.summary(id) {
            app.hub.broadcast("team", json!({ "team": summary }));
        }
    }

    /// Saves and tells the windows.
    async fn changed(&self, id: &str) {
        self.save().await;
        self.emit(id);
    }

    /// Keeps what each member's task has cost, which stays after the task is removed.
    fn capture_scores(&self, id: &str) {
        let (members, terminal) = {
            let state = self.lock();
            let Some(team) = state.team(id) else { return };
            let leader = (team.leader_kind == LeaderKind::Codex)
                .then(|| (ChildKind::Codex, team.leader_id.clone()));
            let members: Vec<(ChildKind, String)> = team
                .children
                .iter()
                .filter(|child| child.kind != ChildKind::Thread)
                .filter_map(|child| Some((child.kind, child.task_id.clone()?)))
                .chain(leader)
                .collect();
            let terminal =
                (team.leader_kind == LeaderKind::Terminal).then(|| team.leader_id.clone());
            (members, terminal)
        };
        let mut scores: Vec<(String, Value)> = members
            .into_iter()
            .filter_map(|(kind, task)| Some((task.clone(), self.score_of(kind, &task)?)))
            .collect();
        scores.extend(terminal.and_then(|task| {
            let score = self.app().ok()?.claude.summary(&task).ok()?.score?;
            Some((task, serde_json::to_value(score).ok()?))
        }));
        let mut state = self.lock();
        if let Some(team) = state.team_mut(id) {
            for (task, score) in scores {
                team.score_members.insert(task, score);
            }
        }
    }

    fn score_of(&self, kind: ChildKind, task: &str) -> Option<Value> {
        match kind {
            ChildKind::Agent => serde_json::to_value(self.claude.get(task)?.score).ok(),
            ChildKind::Codex => {
                let score = self.app().ok()?.gp.runner.meta(task)?.score?;
                serde_json::to_value(score).ok()
            }
            // An ordinary task's score is added up from its turns as they end.
            ChildKind::Thread => None,
        }
    }

    // ------------------------------------------------------------- timers

    /// Runs `work` after `delay`, replacing what was planned under the same key.
    fn later(
        self: &Arc<Self>,
        key: String,
        delay: Duration,
        work: impl FnOnce(Arc<Teams>) -> BoxFuture<'static, ()> + Send + 'static,
    ) {
        if self.stopping.is_cancelled() {
            return;
        }
        let teams = Arc::downgrade(self);
        let mut state = self.lock();
        state.next_timer += 1;
        let generation = state.next_timer;
        let mine = key.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(delay.max(Duration::from_millis(20))).await;
            let Some(teams) = teams.upgrade() else { return };
            {
                let mut state = teams.lock();
                if state.timers.get(&mine).map(|(at, _)| *at) != Some(generation) {
                    return;
                }
                state.timers.remove(&mine);
            }
            work(teams).await;
        });
        if let Some((_, old)) = state.timers.insert(key, (generation, task.abort_handle())) {
            old.abort();
        }
    }

    /// Whether something was planned under `key`.
    fn cancel_timer(&self, key: &str) -> bool {
        match self.lock().timers.remove(key) {
            Some((_, timer)) => {
                timer.abort();
                true
            }
            None => false,
        }
    }

    // ------------------------------------------------------------- removal

    /// Deletes a team with its leader and every child task. The leader's own removal
    /// brings this on, so the team is gone before its tasks are removed.
    pub async fn remove_team(&self, id: &str) -> anyhow::Result<bool> {
        let (team, grants) = {
            let mut state = self.lock();
            let Some(at) = state.teams.iter().position(|team| team.id == id) else {
                return Ok(false);
            };
            let team = state.teams.remove(at);
            state.working_leaders.remove(id);
            state.approvals.retain(|approval| approval.team_id != id);
            state.delivering.remove(id);
            let keys: Vec<String> = team
                .children
                .iter()
                .map(|child| format!("resume:{}", child.id))
                .chain([
                    format!("gather:{id}"),
                    format!("delivery:{id}"),
                    format!("settle:{id}"),
                ])
                .collect();
            for key in keys {
                if let Some((_, timer)) = state.timers.remove(&key) {
                    timer.abort();
                }
            }
            let mut grants: Vec<String> = team
                .children
                .iter()
                .flat_map(|child| {
                    [
                        state.child_grants.remove(&child.id),
                        state.worker_grants.remove(&child.id),
                    ]
                })
                .flatten()
                .collect();
            grants.extend(state.codex_mounts.remove(&team.leader_id));
            (team, grants)
        };
        let app = self.app()?;
        for grant in grants {
            app.builtin_mcp.http.revoke(&grant);
        }
        for child in &team.children {
            let Some(task) = &child.task_id else { continue };
            if let Err(error) = self.remove_task(child.kind, task).await {
                tracing::warn!("team {id}: removing a child's task: {error:#}");
            }
        }
        for retired in &team.retired_leaders {
            self.remove_leader(id, retired.kind, &retired.id).await;
        }
        self.remove_leader(id, team.leader_kind, &team.leader_id)
            .await;
        let folder = self.team_folder(id);
        if folder.is_dir()
            && let Err(error) = std::fs::remove_dir_all(&folder)
        {
            tracing::warn!("cannot delete the files of a team: {error}");
        }
        self.save().await;
        let _order = lock(&self.publishing);
        app.hub.broadcast("teamRemoved", json!({ "teamId": id }));
        Ok(true)
    }

    async fn remove_leader(&self, team_id: &str, kind: LeaderKind, task: &str) {
        let kind = match kind {
            LeaderKind::Thread => ChildKind::Thread,
            LeaderKind::Codex => ChildKind::Codex,
            LeaderKind::Terminal => return self.remove_terminal_leader(team_id, task),
            LeaderKind::Agy => {
                let Ok(app) = self.app() else { return };
                if app.agy_tasks.meta(task).is_some()
                    && let Err(error) = app.agy_tasks.remove(task).await
                {
                    tracing::warn!("removing a team's leader: {error:#}");
                }
                return;
            }
        };
        if self.task_exists(kind, task)
            && let Err(error) = self.remove_task(kind, task).await
        {
            tracing::warn!("removing a team's leader: {error:#}");
        }
    }

    /// Only a Claude Code task this team made goes: an imported team can name one of the
    /// user's own, which stays.
    fn remove_terminal_leader(&self, team_id: &str, task: &str) {
        let Ok(app) = self.app() else { return };
        let ours = app
            .claude
            .summary(task)
            .is_ok_and(|summary| summary.team["id"] == team_id);
        if ours && let Err(error) = app.claude.remove(task) {
            tracing::warn!("removing a team's leader: {error:#}");
        }
    }

    /// The team a task leads.
    pub fn team_led_by(&self, task_id: &str) -> Option<String> {
        let state = self.lock();
        state
            .teams
            .iter()
            .find(|team| team.leader_id == task_id)
            .map(|team| team.id.clone())
    }

    fn team_folder(&self, id: &str) -> PathBuf {
        self.home.join("teams").join(id)
    }

    /// Whether a child of a team in a folder that overlaps `workspace` is still working: a
    /// preset that writes there waits for it.
    pub(crate) fn writing_in(&self, workspace: &str) -> bool {
        let teams: Vec<Team> = self
            .lock()
            .teams
            .iter()
            .filter(|team| !team.is_retired_eco())
            .cloned()
            .collect();
        teams.iter().any(|team| {
            held_by_working_child(team, workspace, |child| {
                matches!(self.child_state(child), "running" | "approval" | "resuming")
            })
        })
    }

    // ------------------------------------------------------------- Codex

    /// What ad-codex reports, handled here in order. Never calls back into Codex.
    pub fn codex_event(&self, event: &CodexEvent) {
        let heard = match event {
            CodexEvent::Approval { .. } | CodexEvent::Finished { .. } | CodexEvent::Removed(_) => {
                true
            }
            // Only for a task whose request waits: its view may have answered it.
            CodexEvent::Task(task) => task["id"].as_str().is_some_and(|id| self.has_approvals(id)),
            _ => false,
        };
        if heard {
            let _ = self.events.send(Event::Codex(event.clone()));
        }
    }

    fn has_approvals(&self, task_id: &str) -> bool {
        self.lock()
            .approvals
            .iter()
            .any(|approval| approval.task_id == task_id)
    }

    /// Whether the user's custom instructions go to a Codex task: its team's choice for
    /// a member, as for the team's other members.
    pub fn personalizes_codex(&self, task: &ad_codex::store::Meta) -> bool {
        let Some(mark) = task.team.clone().or_else(|| self.codex_team(&task.id)) else {
            return true;
        };
        match mark["id"].as_str().and_then(|id| self.team(id)) {
            Some(team) if !team.is_retired_eco() => {
                self.personalizes(&team, mark["childId"].as_str().is_none())
            }
            _ => true,
        }
    }

    /// `{id, childId}` or `{id, role: "leader"}` of a Codex task a team owns, as the
    /// team's record says. The task keeps the same mark; this one also covers tasks saved
    /// without it, and is added on the way to the windows.
    pub fn codex_team(&self, task_id: &str) -> Option<Value> {
        let state = self.lock();
        let (team_id, child_id) = state.by_task(task_id)?;
        let team = state.team(&team_id)?;
        match child_id {
            Some(child_id) => team
                .child(&child_id)
                .filter(|child| child.kind == ChildKind::Codex)
                .map(|_| json!({ "id": team_id, "childId": child_id })),
            None => (team.leader_kind == LeaderKind::Codex)
                .then(|| json!({ "id": team_id, "role": "leader" })),
        }
    }

    /// Marks a Codex task summary with the team that owns it.
    pub fn decorate_codex(&self, summary: &mut Value) {
        let Some(id) = summary["id"].as_str() else {
            return;
        };
        if let Some(team) = self.codex_team(id)
            && let Some(summary) = summary.as_object_mut()
        {
            summary.insert("team".into(), team);
        }
    }

    /// Whether a team leads with the task or has it as a child, whatever its kind.
    pub fn owns_task(&self, task_id: &str) -> bool {
        self.lock().by_task(task_id).is_some()
    }

    pub fn is_codex_child(&self, task_id: &str) -> bool {
        self.codex_team(task_id)
            .is_some_and(|team| team["childId"].is_string())
    }

    // ------------------------------------------------------------- AGY

    /// What an AGY task reports, handled here in order. Never calls back into the runner.
    pub fn agy_event(&self, event: &AgyEvent) {
        if matches!(event, AgyEvent::Finished { .. } | AgyEvent::Removed(_)) {
            let _ = self.events.send(Event::Agy(event.clone()));
        }
    }

    /// `{id, role: "leader"}` of an AGY task a team leads with. AGY is no other member's
    /// task: a child runs headless.
    pub fn agy_team(&self, task_id: &str) -> Option<Value> {
        let state = self.lock();
        let (team_id, child_id) = state.by_task(task_id)?;
        let team = state.team(&team_id)?;
        (child_id.is_none() && team.leader_kind == LeaderKind::Agy)
            .then(|| json!({ "id": team_id, "role": "leader" }))
    }

    pub fn decorate_agy(&self, summary: &mut Value) {
        let Some(id) = summary["id"].as_str() else {
            return;
        };
        if let Some(team) = self.agy_team(id)
            && let Some(summary) = summary.as_object_mut()
        {
            summary.insert("team".into(), team);
        }
    }

    /// Whether the user's custom instructions go to an AGY task: its team's choice for a
    /// leader.
    pub fn personalizes_agy(&self, task: &ad_claude::agy_tasks::Meta) -> bool {
        let Some(mark) = task.team.clone().or_else(|| self.agy_team(&task.id)) else {
            return true;
        };
        match mark["id"].as_str().and_then(|id| self.team(id)) {
            Some(team) if !team.is_retired_eco() => self.personalizes(&team, true),
            _ => true,
        }
    }
}

/// Whether a child of `team` that `working` calls working works in `workspace` (or a folder
/// of it): a preset that writes there waits for that child. A child with a folder of its own
/// holds only that folder, not the team's.
fn held_by_working_child(team: &Team, workspace: &str, working: impl Fn(&Child) -> bool) -> bool {
    team.children.iter().any(|child| {
        working(child) && crate::presets::workspaces_overlap(workspace, child.work_folder(team))
    })
}

impl owner::Owner for Teams {
    fn guard(&self, thread: &Thread) -> anyhow::Result<()> {
        let Some(mark) = owner::team_of(thread) else {
            return Ok(());
        };
        let team_id = mark["id"].as_str().unwrap_or_default();
        let state = self.lock();
        let Some(team) = state.team(team_id) else {
            // A team imported without its record: its leader is not run on its own.
            if mark["role"] == "leader" {
                anyhow::bail!(SWITCHED_AWAY);
            }
            return Ok(());
        };
        if team
            .retired_leaders
            .iter()
            .any(|entry| entry.id == thread.id)
            || (mark["role"] == "leader"
                && !team.leader_id.is_empty()
                && team.leader_id != thread.id
                && !state.switching.contains(team_id))
        {
            anyhow::bail!(SWITCHED_AWAY);
        }
        if team.is_retired_eco() {
            anyhow::bail!(RETIRED_ECO);
        }
        Ok(())
    }

    fn policy(&self, thread: &Thread) -> Option<owner::TurnPolicy> {
        self.turn_policy(thread)
    }

    fn goal_parked(&self, thread_id: &str) -> bool {
        let team = {
            let state = self.lock();
            match state.by_task(thread_id) {
                Some((id, None)) => state.team(&id).cloned(),
                _ => None,
            }
        };
        team.is_some_and(|team| team.leader_kind == LeaderKind::Thread && self.goal_waiting(&team))
    }

    fn heard(&self, heard: Heard) {
        let _ = self.events.send(Event::Task(heard));
    }
}

/// Why work is not handed to a provider the app no longer has: it is never moved to
/// another one.
fn retired_message(provider: &str) -> String {
    format!(
        "{} は廃止されました。別のプロバイダーを選んでください",
        prompts::provider_name(provider)
    )
}

fn read_saved(file: &std::path::Path) -> anyhow::Result<(Value, Option<String>)> {
    let text = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((Value::Null, None));
        }
        Err(error) => return Err(error).context("teams.json を読めません"),
    };
    match serde_json::from_slice(&text) {
        Ok(value) => Ok((value, None)),
        Err(error) => {
            let aside = file.with_extension(format!("broken-{}.json", now_ms()));
            std::fs::rename(file, &aside).context("壊れた teams.json を退避できません")?;
            tracing::warn!("teams.json cannot be read and was moved aside: {error}");
            Ok((
                Value::Null,
                Some(format!(
                    "チームの記録が壊れていたため {} に退避しました。",
                    aside.display()
                )),
            ))
        }
    }
}

/// A fixed API-price equivalent, added up as web/shared/usage-score.js does: a missing
/// score is unknown, never free.
pub(crate) fn add_scores<'a>(scores: impl Iterator<Item = &'a Value>) -> Value {
    let (mut points, mut priced, mut unpriced) = (0.0, 0u64, 0u64);
    for score in scores {
        points += score["points"].as_f64().unwrap_or(0.0);
        priced += score["priced"].as_u64().unwrap_or(0);
        unpriced += score["unpriced"].as_u64().unwrap_or(1);
    }
    json!({ "points": points, "priced": priced, "unpriced": unpriced })
}

fn add_member_score(members: &mut Map<String, Value>, task: &str, score: Option<Value>) {
    let score = score.unwrap_or_else(|| json!({ "points": 0, "priced": 0, "unpriced": 1 }));
    let total = match members.get(task) {
        Some(before) => add_scores([before, &score].into_iter()),
        None => score,
    };
    members.insert(task.to_string(), total);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn team(children: Value) -> Team {
        serde_json::from_value(json!({
            "id": "t1", "secret": "s", "workspace": "C:/work/team", "leaderId": "lead",
            "children": children,
        }))
        .unwrap()
    }

    fn child(id: &str, folder: &str) -> Value {
        json!({ "id": id, "name": id, "provider": "gpt", "model": "m", "kind": "thread",
            "taskId": "task", "folder": folder })
    }

    /// A preset that writes in a folder waits for the children working there, and only for
    /// them: a child with a folder of its own does not hold the team's.
    #[test]
    fn a_preset_waits_only_for_the_children_working_where_it_writes() {
        let other = team(json!([child("own", "C:/work/task-1")]));
        // The preset writes in the team's folder (or anywhere else than the child's own).
        assert!(!held_by_working_child(&other, "C:/work/team", |_| true));
        assert!(!held_by_working_child(&other, "C:/work/task-2", |_| true));
        // Writing in the child's folder, it waits for that child, also below it.
        assert!(held_by_working_child(&other, "C:/work/task-1", |_| true));
        assert!(held_by_working_child(&other, "C:/work/task-1/src", |_| {
            true
        }));
        // A child that is not working holds nothing.
        assert!(!held_by_working_child(&other, "C:/work/task-1", |_| false));
        // A child without a folder of its own works in the team's.
        let same = team(json!([{
            "id": "alpha", "name": "alpha", "provider": "gpt", "model": "m",
            "kind": "thread", "taskId": "task",
        }]));
        assert!(held_by_working_child(&same, "C:/work/team", |_| true));
        assert!(held_by_working_child(&same, "C:/work/team/inner", |_| true));
        assert!(!held_by_working_child(&same, "C:/work/team2", |_| true));
    }
}
