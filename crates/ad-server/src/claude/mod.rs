//! Claude Code tasks (CL): ad-claude's manager wired to the data folder's settings, prices,
//! built-in MCP servers and image generation, and to the windows. The requests are in
//! `rpc/terminals.rs`; the paths Claude Code's hooks report to are in [`hooks`].

pub mod fallback;
pub mod hooks;
mod settings;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use ad_builtin_mcp::ServerSpec;
use ad_claude::auth::Auth;
use ad_claude::launch::{self, Env};
use ad_claude::manager::{
    CustomLaunch, Environment, Event, FindClaude, HookReport, Host, Lease, LimitedTurn, Manager,
    Options, Refusal, TaskMcp, TaskSettings, TeamLaunch, Timing,
};
use ad_claude::pty::NativePty;
use ad_claude::usage::{Pricer, Rates};
use ad_config::pricing::Pricing;
use ad_config::{Accounts, Snapshot};
use anyhow::Context as _;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::backend::Backend;
use crate::bridge::{self, route::Kind};
use crate::builtin_mcp::BuiltinMcp;
use crate::config::AppPaths;
use crate::gp;
use crate::hub::Hub;
use crate::presets::TerminalSignal;
use crate::tasks::TERMINAL;
use crate::teams::TerminalReport;

/// The `claude` to run instead of the one on the PATH: for trying the app with a stand-in.
pub const CLAUDE_ENV: &str = "AGENT_PLANET_CLAUDE";

/// How long a price list is used before the catalog is asked again.
const PRICES_FOR: Duration = Duration::from_secs(60);

/// Where CL tasks find Claude Code. Tests point all of it at a temporary folder: they never
/// run or read the user's own.
#[derive(Clone)]
pub struct ClaudeOptions {
    /// What tasks start from. Claude Code's data folder is found in it.
    pub environment: Environment,
    pub find_claude: FindClaude,
    /// Where Antigravity's `agy` is (see [`crate::agy`]).
    pub find_agy: FindClaude,
    /// The program Claude Code's hooks run: this server (see main.rs).
    pub hook_program: PathBuf,
}

impl ClaudeOptions {
    /// The user's Claude Code.
    pub fn system(hook_program: PathBuf) -> ClaudeOptions {
        ClaudeOptions {
            environment: Arc::new(Env::current),
            find_claude: Arc::new(|env: &Env| match env.get(CLAUDE_ENV) {
                Some(chosen) => Some(PathBuf::from(chosen)).filter(|file| file.is_file()),
                None => launch::find_claude(env, &|file| file.is_file()),
            }),
            find_agy: Arc::new(|env: &Env| match env.get(ad_claude::agy::AGY_ENV) {
                Some(chosen) => Some(PathBuf::from(chosen)).filter(|file| file.is_file()),
                None => ad_claude::agy::find_agy(env, &|file| file.is_file()),
            }),
            hook_program,
        }
    }
}

/// What the manager reports, passed on by a task of its own.
enum Report {
    Window(&'static str, Value),
    /// A task is gone: what its subagents showed goes with it.
    Removed(String),
    /// What task presets hear of a task that may be their parent.
    Preset(TerminalSignal),
    /// What teams hear of a task that may be their leader.
    Team(TerminalReport),
    TurnEnded,
    /// A usage limit stopped a task's turn.
    UsageLimit(String, Box<LimitedTurn>),
}

/// What the manager needs from the server.
struct ServerHost {
    hook_url: String,
    backend: Arc<Backend>,
    builtin_mcp: Arc<BuiltinMcp>,
    /// Filled before a window can ask for a task to start.
    app: gp::AppSlot,
    /// The manager reports with its lock held, and the hub's lock is held while a new window's
    /// first frame reads the tasks: broadcasting from here could deadlock. A task of its own
    /// broadcasts, in the order reported. (It also gives GP the async runtime it needs, which
    /// the terminal's reader thread does not have.)
    reports: mpsc::UnboundedSender<Report>,
}

/// A server one start of Claude Code was given.
pub(crate) struct Grant {
    pub(crate) builtin_mcp: Arc<BuiltinMcp>,
    pub(crate) id: String,
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.builtin_mcp.http.revoke(&self.id);
    }
}

/// `spec` as an entry of Claude Code's `mcpServers`, with its own limit on a call in
/// milliseconds. Without one Claude Code gives up on an HTTP server's call after five idle
/// minutes, as long as a drawing may take. `MCP_TOOL_TIMEOUT` in its environment would not:
/// it would only replace the day-long default of every server, the user's own too.
pub(crate) fn claude_entry(spec: &ServerSpec) -> Value {
    let mut entry = spec.claude_entry();
    if let Some(limit) = spec.tool_timeout {
        entry["timeout"] = u64::try_from(limit.as_millis()).unwrap_or(u64::MAX).into();
    }
    entry
}

/// The servers of one start being put together.
#[derive(Default)]
struct Given {
    servers: Map<String, Value>,
    grants: Vec<Grant>,
}

impl Given {
    fn add(&mut self, host: &ServerHost, spec: &ServerSpec, grant: String) {
        self.servers.insert(spec.name.clone(), claude_entry(spec));
        self.grants.push(Grant {
            builtin_mcp: host.builtin_mcp.clone(),
            id: grant,
        });
    }
}

impl From<Given> for TaskMcp {
    fn from(given: Given) -> TaskMcp {
        let lease: Option<Lease> = match given.grants.is_empty() {
            true => None,
            false => Some(Box::new(given.grants)),
        };
        TaskMcp {
            servers: given.servers,
            lease,
        }
    }
}

impl ServerHost {
    /// What every task of its own gets, however it delegates.
    fn own_mcp(&self, workspace: &Path) -> Given {
        let mut given = Given {
            servers: self.builtin_mcp.for_claude(workspace),
            grants: Vec::new(),
        };
        if let Some(app) = self.app.get().and_then(Weak::upgrade) {
            match gp::grant_image_server(&app, workspace.to_path_buf()) {
                Ok(Some((grant, spec))) => given.add(self, &spec, grant.id),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!("Claude Code starts without image generation: {error:#}");
                }
            }
        }
        given
    }
}

impl Host for ServerHost {
    fn hook_url(&self) -> String {
        self.hook_url.clone()
    }

    fn settings(&self) -> TaskSettings {
        settings::for_tasks(&self.backend.settings.get())
    }

    /// The desktop tool, image generation and the tool that runs subagents of another kind,
    /// as in the old app.
    fn task_mcp(&self, task: &str, workspace: &Path) -> TaskMcp {
        let mut given = self.own_mcp(workspace);
        if let Some(app) = self.app.get().and_then(Weak::upgrade) {
            match app.bridge.claude_server(task, workspace) {
                Ok(Some((grant, spec))) => given.add(self, &spec, grant),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!("Claude Code starts without its subagent tool: {error:#}");
                }
            }
        }
        given.into()
    }

    fn custom_model(&self, custom: &str) -> Option<String> {
        bridge::orchestrator(&self.backend.settings.get(), Kind::Claude, custom)
            .map(|(model, _)| model)
    }

    /// As [`Host::task_mcp`], with the worker's server in place of the subagent tool.
    fn custom_launch(
        &self,
        task: &str,
        custom: &str,
        workspace: &Path,
    ) -> anyhow::Result<CustomLaunch> {
        let app = self
            .app
            .get()
            .and_then(Weak::upgrade)
            .context("アプリを終了しています")?;
        let (model, instructions, grant, spec) =
            app.bridge.claude_worker(task, custom, workspace)?;
        let mut given = self.own_mcp(workspace);
        given.add(self, &spec, grant);
        Ok(CustomLaunch {
            model,
            instructions,
            mcp: given.into(),
        })
    }

    /// What a team's leader starts with. The manager's lock is held: nothing of it may be
    /// called from here.
    fn team_launch(
        &self,
        task: &str,
        team: &Value,
        workspace: &Path,
    ) -> anyhow::Result<TeamLaunch> {
        let app = self
            .app
            .get()
            .and_then(Weak::upgrade)
            .context("アプリを終了しています")?;
        app.teams.leader_launch(task, team, workspace)
    }

    /// A leader starts only when how its Claude Code is paid is what the user agreed to,
    /// as with the runs without a terminal.
    fn team_preflight(&self, claude: PathBuf, cwd: PathBuf, env: Env) -> Refusal {
        let auth = self
            .app
            .get()
            .and_then(Weak::upgrade)
            .map(|app| app.claude_auth.clone());
        Box::pin(async move {
            match auth {
                Some(auth) => auth.start_problem(claude, &cwd, &env).await,
                None => Some("アプリを終了しています".to_string()),
            }
        })
    }

    fn turn_ended(&self) {
        let _ = self.reports.send(Report::TurnEnded);
    }

    fn event(&self, event: Event) {
        // A custom model's worker calls are counted anew for each prompt it takes.
        if let Event::Hook {
            id,
            report: HookReport::Prompt { .. },
        } = &event
            && let Some(app) = self.app.get().and_then(Weak::upgrade)
        {
            app.bridge.new_request(id);
        }
        if let Some(signal) = preset_signal(&event) {
            let _ = self.reports.send(Report::Preset(signal));
        }
        if let Some(report) = team_report(&event) {
            let _ = self.reports.send(Report::Team(report));
        }
        let message = match event {
            // Only the teams and presets follow it.
            Event::Hook { .. } => return,
            Event::UsageLimit { id, turn } => {
                let _ = self.reports.send(Report::UsageLimit(id, turn));
                return;
            }
            Event::Terminal(terminal) => ("terminal", json!({ "terminal": terminal })),
            Event::Removed { id } => {
                let _ = self.reports.send(Report::Removed(id.clone()));
                ("terminalRemoved", json!({ "terminalId": id }))
            }
            Event::ApprovalNeeded { id, title } => (
                "notify",
                json!({ "kind": "approval-needed", "terminal": true, "threadId": id,
                    "title": title }),
            ),
            Event::TurnFinished { id, title, failed } => {
                let mut notice = json!({ "kind": "turn-finished", "terminal": true,
                    "threadId": id, "title": title });
                if failed {
                    notice["status"] = "error".into();
                }
                ("notify", notice)
            }
        };
        let _ = self.reports.send(Report::Window(message.0, message.1));
    }
}

fn preset_signal(event: &Event) -> Option<TerminalSignal> {
    Some(match event {
        Event::Terminal(terminal) => TerminalSignal::Changed(terminal.clone()),
        Event::Removed { id } => TerminalSignal::Removed(id.clone()),
        Event::TurnFinished { id, failed, .. } => TerminalSignal::TurnFinished {
            id: id.clone(),
            failed: *failed,
        },
        Event::Hook { id, report } => match report {
            HookReport::Prompt { preset_marks, .. } if !preset_marks.is_empty() => {
                TerminalSignal::Submitted {
                    id: id.clone(),
                    marks: preset_marks.clone(),
                }
            }
            HookReport::Prompt { .. } => return None,
            // As the old app, from the hook too: a turn that ends while the task already
            // shows idle is not announced.
            HookReport::Stopped { error } => TerminalSignal::TurnFinished {
                id: id.clone(),
                failed: error.is_some(),
            },
        },
        Event::ApprovalNeeded { .. } | Event::UsageLimit { .. } => return None,
    })
}

fn team_report(event: &Event) -> Option<TerminalReport> {
    Some(match event {
        Event::Terminal(terminal) => TerminalReport::Changed(terminal.clone()),
        Event::Removed { id } => TerminalReport::Removed(id.clone()),
        Event::Hook { id, report } => TerminalReport::Hook {
            id: id.clone(),
            report: report.clone(),
        },
        Event::ApprovalNeeded { .. } | Event::TurnFinished { .. } | Event::UsageLimit { .. } => {
            return None;
        }
    })
}

struct CatalogPrices {
    backend: Arc<Backend>,
    list: Mutex<Option<(Instant, Arc<Snapshot>)>>,
}

impl CatalogPrices {
    /// A conversation is priced reply by reply, so the list is kept for a while.
    fn list(&self) -> Arc<Snapshot> {
        let mut list = self.list.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((read, snapshot)) = &*list
            && read.elapsed() < PRICES_FOR
        {
            return snapshot.clone();
        }
        // Claude's list ships with the app; no account has to be read for it.
        let settings = self.backend.settings.get();
        let snapshot = Arc::new(
            self.backend
                .catalog
                .snapshot(&settings, &Accounts::default()),
        );
        *list = Some((Instant::now(), snapshot.clone()));
        snapshot
    }
}

impl Pricer for CatalogPrices {
    fn rates(&self, model: &str) -> Option<Rates> {
        match self.list().find("anthropic", model)?.pricing.as_ref()? {
            // Both are the catalog's JSON shape.
            Pricing::PerToken(table) => {
                serde_json::from_value(serde_json::to_value(table).ok()?).ok()
            }
            Pricing::DeepSeek { .. } => None,
        }
    }

    fn agy_rates(&self, model: &str, at_ms: i64) -> Option<Rates> {
        let model = ad_claude::agy::model_family(model);
        if model.starts_with("claude-") {
            return self.rates(model);
        }
        let table = ad_config::pricing::agy_gemini_rates(model, at_ms)?;
        serde_json::from_value(serde_json::to_value(table).ok()?).ok()
    }
}

/// Public API rates for Claude Code and Antigravity's subscription usage.
pub(crate) fn prices(backend: Arc<Backend>) -> Arc<dyn Pricer> {
    Arc::new(CatalogPrices {
        backend,
        list: Mutex::default(),
    })
}

/// The consent to how runs without a terminal are paid (the old app's file name).
pub fn auth(options: &ClaudeOptions, paths: &AppPaths) -> Arc<Auth> {
    Arc::new(Auth::load(
        paths.home.join("claude-auth-consent.json"),
        options.environment.clone(),
        options.find_claude.clone(),
    ))
}

/// What CL tasks share with the rest of the app.
pub struct Shared {
    pub hub: Arc<Hub>,
    pub backend: Arc<Backend>,
    pub builtin_mcp: Arc<BuiltinMcp>,
    /// For image generation, whose pictures use the Codex account's allowance.
    pub gp: Arc<ad_codex::Gp>,
    /// The App, which is built after this.
    pub app: gp::AppSlot,
}

/// Loads the saved tasks. `port` is the server's own, which the hooks report to. Must be called
/// inside a Tokio runtime.
pub fn start(
    options: ClaudeOptions,
    paths: &AppPaths,
    port: u16,
    shared: Shared,
) -> anyhow::Result<Manager> {
    let Shared {
        hub,
        backend,
        builtin_mcp,
        gp,
        app,
    } = shared;
    let (reports, mut queued) = mpsc::unbounded_channel();
    // Ends with the manager, which holds the sending side.
    let slot = app.clone();
    tokio::spawn(async move {
        while let Some(report) = queued.recv().await {
            match report {
                Report::Window(event, fields) => hub.broadcast(event, fields),
                Report::Removed(task) => {
                    if let Some(app) = slot.get().and_then(Weak::upgrade) {
                        app.bridge.forget(&task);
                        // Its side chat goes with it.
                        let tasks = app.tasks.clone();
                        tokio::spawn(async move {
                            tasks.side_chat_source_removed(TERMINAL, &task).await;
                        });
                    }
                }
                Report::Preset(signal) => {
                    if let Some(app) = slot.get().and_then(Weak::upgrade) {
                        app.presets.terminal_event(signal);
                    }
                }
                Report::Team(report) => {
                    if let Some(app) = slot.get().and_then(Weak::upgrade) {
                        app.teams.terminal_report(report);
                    }
                }
                Report::TurnEnded => gp.ordinary_turn_ended(),
                // The app is there: no task's Claude Code starts before it.
                Report::UsageLimit(task, turn) => {
                    if let Some(app) = slot.get().and_then(Weak::upgrade) {
                        fallback::spawn(app, task, *turn);
                    }
                }
            }
        }
    });
    let env = (options.environment)();
    // Without a home folder there is nothing of Claude Code's to read.
    let nowhere = || paths.home.join("no-claude-home");
    Manager::load(Options {
        // The old app's file names.
        store_file: paths.home.join("terminals.json"),
        data_dir: paths.home.clone(),
        claude_home: launch::claude_home(&env).unwrap_or_else(nowhere),
        claude_config: launch::claude_config_file(&env).unwrap_or_else(nowhere),
        hook_program: options.hook_program,
        spawner: Arc::new(NativePty),
        environment: options.environment,
        find_claude: options.find_claude,
        host: Arc::new(ServerHost {
            hook_url: format!(
                "http://127.0.0.1:{port}{}",
                ad_claude::hook_client::HOOK_PATH
            ),
            backend: backend.clone(),
            builtin_mcp,
            app,
            reports,
        }),
        pricer: prices(backend),
        timing: Timing::default(),
    })
}
