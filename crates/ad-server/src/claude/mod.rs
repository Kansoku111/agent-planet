//! Claude Code tasks (CL): ad-claude's manager wired to the data folder's settings, prices and
//! built-in MCP servers, and to the windows. The requests are in `rpc/terminals.rs`; the paths Claude Code's hooks
//! report to are in [`hooks`].

pub mod hooks;
mod settings;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ad_claude::auth::Auth;
use ad_claude::launch::{self, Env};
use ad_claude::manager::{
    Environment, Event, FindClaude, Host, Manager, Options, TaskSettings, Timing,
};
use ad_claude::pty::NativePty;
use ad_claude::usage::{Pricer, Rates};
use ad_config::pricing::Pricing;
use ad_config::{Accounts, Snapshot};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::backend::Backend;
use crate::builtin_mcp::BuiltinMcp;
use crate::config::AppPaths;
use crate::hub::Hub;

/// The `claude` to run instead of the one on the PATH: for trying the app with a stand-in.
pub const CLAUDE_ENV: &str = "AGENT_DESK_PI_CLAUDE";

/// How long a price list is used before the catalog is asked again.
const PRICES_FOR: Duration = Duration::from_secs(60);

/// Where CL tasks find Claude Code. Tests point all of it at a temporary folder: they never
/// run or read the user's own.
#[derive(Clone)]
pub struct ClaudeOptions {
    /// What tasks start from. Claude Code's data folder is found in it.
    pub environment: Environment,
    pub find_claude: FindClaude,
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
            hook_program,
        }
    }
}

/// What the manager needs from the server.
struct ServerHost {
    hook_url: String,
    backend: Arc<Backend>,
    builtin_mcp: Arc<BuiltinMcp>,
    /// The manager reports with its lock held, and the hub's lock is held while a new window's
    /// first frame reads the tasks: broadcasting from here could deadlock. A task of its own
    /// broadcasts, in the order reported.
    events: mpsc::UnboundedSender<(&'static str, Value)>,
}

impl Host for ServerHost {
    fn hook_url(&self) -> String {
        self.hook_url.clone()
    }

    fn settings(&self) -> TaskSettings {
        settings::for_tasks(&self.backend.settings.get())
    }

    fn task_mcp(&self, workspace: &Path) -> Option<Map<String, Value>> {
        Some(self.builtin_mcp.for_claude(workspace))
    }

    fn event(&self, event: Event) {
        let message = match event {
            Event::Terminal(terminal) => ("terminal", json!({ "terminal": terminal })),
            Event::Removed { id } => ("terminalRemoved", json!({ "terminalId": id })),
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
        let _ = self.events.send(message);
    }
}

/// The catalog's prices of Claude models.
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
}

/// The consent to how runs without a terminal are paid (the old app's file name).
pub fn auth(options: &ClaudeOptions, paths: &AppPaths) -> Arc<Auth> {
    Arc::new(Auth::load(
        paths.home.join("claude-auth-consent.json"),
        options.environment.clone(),
        options.find_claude.clone(),
    ))
}

/// Loads the saved tasks. `port` is the server's own, which the hooks report to. Must be called
/// inside a Tokio runtime.
pub fn start(
    options: ClaudeOptions,
    paths: &AppPaths,
    port: u16,
    hub: Arc<Hub>,
    backend: Arc<Backend>,
    builtin_mcp: Arc<BuiltinMcp>,
) -> anyhow::Result<Manager> {
    let (events, mut queued) = mpsc::unbounded_channel::<(&'static str, Value)>();
    // Ends with the manager, which holds the sending side.
    tokio::spawn(async move {
        while let Some((event, fields)) = queued.recv().await {
            hub.broadcast(event, fields);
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
            events,
        }),
        pricer: Arc::new(CatalogPrices {
            backend,
            list: Mutex::default(),
        }),
        timing: Timing::default(),
    })
}
