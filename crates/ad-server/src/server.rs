//! Binds the loopback listener and serves HTTP and the WebSocket until `App::shutdown` is cancelled.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::app::App;
use crate::backend::{Backend, BackendOptions, LIST_MAX_AGE, Lists};
use crate::bridge::{self, Bridge};
use crate::builtin_mcp::BuiltinMcp;
use crate::claude::ClaudeOptions;
use crate::config::{AppPaths, UserFolders};
use crate::desktop::Desktop;
use crate::gp;
use crate::hub::Hub;
use crate::ops::{Ops, OpsOptions};
use crate::presets::Presets;
use crate::setup::Setup;
use crate::side_copies::{self, SideCopies};
use crate::skills::translate::Translator;
use crate::tasks::Tasks;
use crate::tasks::owner::Owners;
use crate::teams::Teams;
use crate::{claude, code_stamp, http, rpc};

/// How long the app stays up after its last window closed (the old app's value).
pub const IDLE_EXIT_AFTER: Duration = Duration::from_secs(30);

/// How often the model lists are checked for age ([`LIST_MAX_AGE`]).
const LIST_CHECK_EVERY: Duration = Duration::from_secs(10 * 60);

/// How long a stopping server waits for requests still being answered.
const DRAIN_FOR: Duration = Duration::from_secs(3);

/// What one listener needs besides the app.
pub struct Site {
    pub app: Arc<App>,
    pub rpc: Arc<rpc::Router>,
    pub web_dist: PathBuf,
    pub dev: bool,
    pub port: u16,
    /// A listener for phones (remote access), not the loopback one.
    pub remote: bool,
}

pub struct ServerConfig {
    pub paths: AppPaths,
    pub web_dist: PathBuf,
    pub dev: bool,
    pub code_stamp: String,
    pub token: String,
    pub backend: BackendOptions,
    /// What tasks run on instead of the data folder's models: a scripted model in tests.
    pub setup: Option<Arc<dyn Setup>>,
    /// The PC's dialogs and programs; tests record what they are asked.
    pub desktop: Arc<dyn Desktop>,
    /// The user's instruction files and skills outside the data folder.
    pub user: UserFolders,
    /// Where usage and costs are read.
    pub ops: OpsOptions,
    /// Where CL tasks find Claude Code; tests run a stand-in or none.
    pub claude: ClaudeOptions,
}

pub struct Running {
    pub app: Arc<App>,
    pub port: u16,
    task: JoinHandle<std::io::Result<()>>,
}

impl Running {
    /// The window's address.
    pub fn url(&self) -> String {
        window_url(self.port, &self.app.token)
    }

    /// Returns once `App::shutdown` was cancelled, the listener is closed and the running
    /// turns are closed and saved.
    pub async fn wait(mut self) -> anyhow::Result<()> {
        let served = self.serve().await;
        // The teams first: a turn the app's end cuts off must stay awaited, not reported.
        self.app.teams.stop_hearing();
        // The presets stop their runs while the tasks they run on still do.
        self.app.presets.shutdown().await;
        tokio::join!(
            self.app.tasks.shutdown(),
            self.app.claude.shutdown(),
            self.app.side_copies.shutdown(),
            self.app.teams.shutdown()
        );
        // After the tasks, which may be waiting for a subagent.
        self.app.bridge.shutdown().await;
        self.app.agy_tasks.shutdown().await;
        // After them all: one may be drawing a picture.
        self.app.gp.shutdown().await;
        self.app.ops.shutdown();
        served
    }

    async fn serve(&mut self) -> anyhow::Result<()> {
        tokio::select! {
            result = &mut self.task => return result?.context("the server stopped"),
            _ = self.app.shutdown.cancelled() => {}
        }
        match tokio::time::timeout(DRAIN_FOR, &mut self.task).await {
            Ok(result) => result?.context("the server stopped")?,
            Err(_) => self.task.abort(),
        }
        Ok(())
    }

    pub async fn stop(self) -> anyhow::Result<()> {
        self.app.shutdown.cancel();
        self.wait().await
    }
}

pub fn window_url(port: u16, token: &str) -> String {
    format!("http://127.0.0.1:{port}/?t={token}")
}

/// A window's URL as the log shows it: whole only when the log goes to a terminal. Started by
/// `launch`, the log is launcher.log, which a user may be asked to share; the token in it
/// would let anyone with it act as the window.
pub fn logged_url(url: &str) -> String {
    use std::io::IsTerminal as _;
    if std::io::stdout().is_terminal() {
        return url.to_string();
    }
    without_token(url)
}

fn without_token(url: &str) -> String {
    match url.split_once("?t=") {
        Some((page, _)) => format!("{page} (the token is in server.json)"),
        None => url.to_string(),
    }
}

/// A new secret for the window's URL.
pub fn new_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("no random numbers: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Listens on the loopback address; when the preferred port stays taken, on any free one.
/// A launch that took over an older instance passes more attempts, to wait for its port.
pub async fn bind(preferred: u16, attempts: u32) -> anyhow::Result<TcpListener> {
    for attempt in 1.. {
        match TcpListener::bind((Ipv4Addr::LOCALHOST, preferred)).await {
            Ok(listener) => return Ok(listener),
            // Windows reports a port reserved by the system as "permission denied".
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                ) => {}
            Err(error) => return Err(error).context("cannot listen on 127.0.0.1"),
        }
        if attempt >= attempts {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .context("cannot listen on 127.0.0.1")
}

pub fn start(config: ServerConfig, listener: TcpListener) -> anyhow::Result<Running> {
    let port = listener.local_addr()?.port();
    std::fs::create_dir_all(&config.paths.my_pc).context("cannot create the data folder")?;
    std::fs::create_dir_all(&config.paths.attachments).context("cannot create the data folder")?;
    let hub = Arc::new(Hub::default());
    let codex = config.backend.codex.clone();
    let open_url = config.backend.open_url.clone();
    let backend = Backend::open(&config.paths, config.backend)?;
    let slot = gp::AppSlot::default();
    let gp = gp::open(&config.paths, &backend, codex, open_url, slot.clone())?;
    let setup = config
        .setup
        .unwrap_or_else(|| backend.clone() as Arc<dyn Setup>);
    let tasks = Tasks::load(
        config.paths.clone(),
        config.user,
        hub.clone(),
        setup.clone(),
    )?;
    tasks.extend(Arc::new(gp::Ordinary {
        gp: gp.clone(),
        backend: backend.clone(),
        previews: config.paths.attachments.clone(),
    }));
    let shutdown = CancellationToken::new();
    let builtin_mcp = BuiltinMcp::new(
        backend.clone(),
        config.paths.home.clone(),
        port,
        shutdown.child_token(),
    );
    tasks.offer_builtin_mcp(builtin_mcp.clone());
    let ops = Ops::open(
        &config.paths,
        &config.web_dist,
        port,
        config.ops,
        &backend,
        hub.clone(),
    )?;
    tasks.count_usage(ops.usage.clone());
    ops.start(shutdown.child_token());
    let claude_auth = claude::auth(&config.claude, &config.paths);
    let agy = crate::agy::Agy::new(&config.claude);
    let agy_tasks = crate::agy_tasks::open(&config.paths, &config.claude, &backend, slot.clone());
    // Before the CL tasks, whose starts may ask it for the subagent tool.
    let bridge = Bridge::start(bridge::Options {
        agy: agy.clone(),
        agy_tasks: agy_tasks.clone(),
        home: config.paths.home.clone(),
        backend: backend.clone(),
        hub: hub.clone(),
        gp: gp.clone(),
        tasks: Arc::downgrade(&tasks),
        claude: config.claude.clone(),
        claude_auth: claude_auth.clone(),
        usage: ops.usage.clone(),
        builtin_mcp: builtin_mcp.clone(),
    })?;
    tasks.bridge_subagents(Arc::new(bridge::Ordinary(Arc::downgrade(&bridge))));
    let side_copies = SideCopies::start(side_copies::Options {
        home: config.paths.home.clone(),
        backend: backend.clone(),
        claude: config.claude.clone(),
        claude_auth: claude_auth.clone(),
        usage: ops.usage.clone(),
        app: slot.clone(),
    })?;
    let translator = Translator::new(&config.paths.home, config.claude.clone());
    let teams = Teams::load(
        &config.paths,
        slot.clone(),
        &config.claude,
        backend.clone(),
        &claude_auth,
    )?;
    let presets = Presets::load(
        &config.paths,
        slot.clone(),
        &config.claude,
        backend.clone(),
        &claude_auth,
    )?;
    tasks.owned_by(Arc::new(Owners(vec![teams.clone(), presets.clone()])));
    let history = ad_builtin_mcp::history::HistoryStore::new(
        &config.paths.home,
        &config.paths.my_pc.to_string_lossy(),
        ad_claude::launch::claude_home(&(config.claude.environment)()),
    )
    .with_agy();
    let improver = Arc::new(crate::skills::improve::Improver::new(
        &config.paths.home,
        history.clone(),
    ));
    let claude = claude::start(
        config.claude,
        &config.paths,
        port,
        claude::Shared {
            hub: hub.clone(),
            backend: backend.clone(),
            builtin_mcp: builtin_mcp.clone(),
            gp: gp.clone(),
            app: slot.clone(),
        },
    )?;
    let app = Arc::new(App {
        ui_build: code_stamp::ui_build(&config.web_dist),
        paths: config.paths,
        code_stamp: config.code_stamp,
        token: config.token,
        hub,
        backend,
        setup,
        tasks,
        teams,
        presets,
        ops,
        claude,
        agy,
        agy_tasks,
        claude_auth,
        gp,
        bridge,
        side_copies: side_copies.clone(),
        history,
        session_turns: Default::default(),
        builtin_mcp,
        translator,
        improver,
        desktop: config.desktop,
        shutdown,
        publishing: Default::default(),
    });
    // Filled before anything of GP runs, so that no report is lost.
    let _ = slot.set(Arc::downgrade(&app));
    app.tasks.side_chat_engines(side_copies);
    if app.backend.settings.get().local_servers().next().is_some() {
        let app = app.clone();
        tokio::spawn(async move {
            tokio::select! {
                result = rpc::refresh_local(&app) => if let Err(error) = result { tracing::warn!(%error, "local model refresh failed"); },
                _ = app.shutdown.cancelled() => {}
            }
        });
    }
    app.gp.start();
    // After Codex: a team may report to a Codex leader as it picks up.
    app.teams.start();
    app.presets.start();
    // Follow-ups saved while a turn ran start again even if the app was closed meanwhile.
    app.tasks.resume_queued();
    tokio::spawn({
        let agy = app.agy.clone();
        let hub = app.hub.clone();
        let closing = app.shutdown.clone();
        async move {
            tokio::select! {
                () = agy.refresh(&hub) => {},
                () = closing.cancelled() => {},
            }
        }
    });
    let site = Arc::new(Site {
        app: app.clone(),
        rpc: Arc::new(rpc::router()),
        web_dist: config.web_dist,
        dev: config.dev,
        port,
        remote: false,
    });
    serve_phones(&site);
    let shutdown = app.shutdown.clone();
    let service = axum::serve(listener, http::routes(site))
        .with_graceful_shutdown(shutdown.cancelled_owned());
    let task = tokio::spawn(async move { service.await });
    Ok(Running { app, port, task })
}

/// Lets remote access serve its listeners for phones: the same app, other checks.
fn serve_phones(local: &Site) {
    let app = Arc::downgrade(&local.app);
    let (rpc, web_dist) = (local.rpc.clone(), local.web_dist.clone());
    let serve = move |listener: TcpListener, closing: CancellationToken| {
        let Some(app) = app.upgrade() else {
            return;
        };
        let port = listener.local_addr().map_or(0, |address| address.port());
        let site = Arc::new(Site {
            app,
            rpc: rpc.clone(),
            web_dist: web_dist.clone(),
            dev: false,
            port,
            remote: true,
        });
        let service = axum::serve(listener, http::routes(site))
            .with_graceful_shutdown(closing.cancelled_owned());
        tokio::spawn(async move {
            if let Err(error) = service.await {
                tracing::warn!("a listener for phones stopped: {error}");
            }
        });
    };
    local
        .app
        .ops
        .remote
        .wire(Box::new(serve), local.app.shutdown.child_token());
}

/// Keeps the model lists of the connected services current while the app runs.
pub async fn keep_lists_current(app: Arc<App>) {
    loop {
        tokio::select! {
            _ = app.ops.models.check(&app, Lists::OlderThan(LIST_MAX_AGE)) => {}
            _ = app.shutdown.cancelled() => return,
        }
        tokio::select! {
            _ = tokio::time::sleep(LIST_CHECK_EVERY) => {}
            _ = app.shutdown.cancelled() => return,
        }
    }
}

/// The window owns the app's lifetime: once no window has been connected for `after` and no agent
/// is working, the server stops. This also covers a window that never connected. With remote
/// access on, the app stays up: phones connect at any time.
pub async fn exit_when_idle(app: Arc<App>, after: Duration) {
    let mut count = app.hub.watch_count();
    loop {
        if *count.borrow_and_update() > 0 {
            if count.changed().await.is_err() {
                return;
            }
            continue;
        }
        tokio::select! {
            changed = count.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = tokio::time::sleep(after) => {
                if !app.busy() && !app.tasks.has_queued() && !app.backend.settings.get().remote_access {
                    tracing::info!("all windows closed; shutting down");
                    app.shutdown.cancel();
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_logged_url_leaves_the_token_out() {
        let url = window_url(4000, "secret-token");
        let logged = without_token(&url);
        assert!(!logged.contains("secret-token"), "{logged}");
        assert!(logged.starts_with("http://127.0.0.1:4000/"), "{logged}");
    }
}
