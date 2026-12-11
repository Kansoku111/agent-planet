//! Updates of this app and of what it runs (the old server/update-checks.js and
//! app-update.js).
//!
//! The app updates itself only from a source someone configured ([`release::Source`]), and only
//! an install made from a release can be replaced ([`apply`]). The bundled Codex comes with the
//! app's releases, so a newer one is only announced, and dsh is no part of this version.
//! Claude Code and Antigravity's agy are the user's own programs and update themselves
//! (`claude update`, `agy update`).

mod agy;
pub mod apply;
mod claude;
mod cli;
mod packages;
mod process;
pub mod release;
mod restart;
pub mod resume;
pub mod version;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use serde::Serialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub use agy::AGY_MANIFESTS;
pub use claude::NPM_REGISTRY;
pub(crate) use packages::{InstallError, install as install_packages, needed as packages_needed};
pub(crate) use process::kill_tree;
use release::{Release, Source};
pub use restart::CARGO_ENV;

use crate::app::App;
use crate::claude::ClaudeOptions;
use crate::hub::Hub;
use crate::ops::source::{self, SourceRun};

const FIRST_CHECK: Duration = Duration::from_secs(15);
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const BUSY: &str = "作業中のタスクがあります。終わってから更新してください";
const NOTHING_TO_INSTALL: &str = "入れられる新しい版がありません";
// One applier at a time: two would swap the files and start the app under each other.
const UPDATING: &str = "更新の準備中です";
const RESTARTING: &str = "再起動の準備中です";

/// What updates work with. By default nothing: no program to start again, no source and none of
/// the user's programs (tests, and until the app says otherwise in src/main.rs).
pub struct UpdateOptions {
    /// The running program: it applies updates from a copy of itself, and is started again.
    pub program: Option<PathBuf>,
    /// The options this server was started with; a restart starts it the same way.
    pub args: Vec<String>,
    /// [`release::REPOSITORY_ENV`]; without it the data folder's `update-source.json` counts.
    pub repository: Option<String>,
    /// Fallback repository when neither `repository` nor `update-source.json` is set (tests leave
    /// this `None`; `src/main.rs` sets [`release::DEFAULT_REPOSITORY`]).
    pub default_repository: Option<String>,
    /// Where the user's Claude Code and agy are.
    pub claude: Option<ClaudeOptions>,
    pub npm_registry: String,
    /// Where agy's release manifests are.
    pub agy_manifests: String,
    /// The checkout the program was built from (src/ops/source.rs): a restart builds it anew.
    pub source: Option<SourceRun>,
    /// What builds it: `cargo` on PATH, or [`restart::CARGO_ENV`].
    pub cargo: PathBuf,
}

impl Default for UpdateOptions {
    fn default() -> Self {
        UpdateOptions {
            program: None,
            args: Vec::new(),
            repository: None,
            default_repository: None,
            claude: None,
            npm_registry: NPM_REGISTRY.to_string(),
            agy_manifests: AGY_MANIFESTS.to_string(),
            source: None,
            cargo: PathBuf::from("cargo"),
        }
    }
}

/// `ReleaseItem` in web/src/types.ts.
#[derive(Clone, Debug, Default, Serialize)]
struct ReleaseItem {
    installed: String,
    available: Option<String>,
    error: Option<String>,
    prompt: Option<String>,
}

/// One of the user's own programs; `installed` is None when it is not there.
#[derive(Clone, Debug, Default, Serialize)]
struct CliItem {
    installed: Option<String>,
    available: Option<String>,
    error: Option<String>,
    updating: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    #[default]
    Idle,
    Downloading,
    Installing,
}

/// `AppRelease` in web/src/types.ts.
#[derive(Clone, Debug, Default, Serialize)]
struct AppItem {
    installed: String,
    available: Option<String>,
    url: Option<String>,
    /// How this install can take a release: "zip", or null when it cannot.
    method: Option<&'static str>,
    phase: Phase,
    error: Option<String>,
}

/// `Updates` in web/src/types.ts.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct View {
    checking: bool,
    checked_at: Option<i64>,
    /// Running from a source checkout.
    source: bool,
    codex: ReleaseItem,
    claude: CliItem,
    agy: CliItem,
    app: Option<AppItem>,
}

/// A program of the user's that updates itself.
#[derive(Clone, Copy, Debug)]
pub enum Cli {
    Claude,
    Agy,
}

impl Cli {
    fn name(self) -> &'static str {
        match self {
            Cli::Claude => "Claude Code",
            Cli::Agy => "agy",
        }
    }

    fn item(self, view: &mut View) -> &mut CliItem {
        match self {
            Cli::Claude => &mut view.claude,
            Cli::Agy => &mut view.agy,
        }
    }

    async fn installed(self, options: &ClaudeOptions) -> anyhow::Result<Option<String>> {
        match self {
            Cli::Claude => claude::installed(options).await,
            Cli::Agy => agy::installed(options).await,
        }
    }

    /// Runs the program's own updater; false when it is not installed.
    async fn update(self, options: &ClaudeOptions) -> anyhow::Result<bool> {
        match self {
            Cli::Claude => claude::update(options).await,
            Cli::Agy => agy::update(options).await,
        }
    }
}

struct State {
    view: View,
    /// The newest release found, for the install button.
    found: Option<(Source, Release)>,
    /// A failed update stays on screen until the next try.
    failed: Option<String>,
}

struct Install {
    root: PathBuf,
    version: String,
}

impl Install {
    /// The install the program runs from, when it was made from a release.
    fn of(program: &Path) -> Option<Install> {
        let root = program.parent()?;
        let info = release::release_info(root)?;
        Some(Install {
            root: root.to_path_buf(),
            version: info.version,
        })
    }
}

pub struct Updates {
    home: PathBuf,
    web_dist: PathBuf,
    /// The port a restarted server takes over.
    port: u16,
    options: UpdateOptions,
    install: Option<Install>,
    hub: Arc<Hub>,
    state: Mutex<State>,
    checking: tokio::sync::Mutex<()>,
    /// Checks that finished: a check asked for while one runs is answered by that one.
    checked: AtomicU64,
    restarting: AtomicBool,
}

fn first_line(error: &str) -> String {
    let line = error
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    line.trim().chars().take(300).collect()
}

/// The error with its causes, on one line.
fn said(error: &anyhow::Error) -> String {
    first_line(&format!("{error:#}"))
}

impl Updates {
    pub fn open(
        home: &Path,
        web_dist: &Path,
        port: u16,
        options: UpdateOptions,
        hub: Arc<Hub>,
    ) -> Arc<Updates> {
        let install = options.program.as_deref().and_then(Install::of);
        let failed = apply::take_failure(home).map(|failure| {
            if failure.restart {
                format!(
                    "新しいビルドが起動しなかったので、元の版で動いています: {}",
                    first_line(&failure.error)
                )
            } else {
                format!(
                    "{} に更新できなかったので、元の版に戻しました: {}",
                    failure.to,
                    first_line(&failure.error)
                )
            }
        });
        let view = View {
            checking: false,
            checked_at: None,
            source: restart::checkout(web_dist).is_some(),
            codex: ReleaseItem {
                installed: ad_codex::CODEX_VERSION.to_string(),
                ..ReleaseItem::default()
            },
            claude: CliItem::default(),
            agy: CliItem::default(),
            app: None,
        };
        let updates = Updates {
            home: home.to_path_buf(),
            web_dist: web_dist.to_path_buf(),
            port,
            options,
            install,
            hub,
            state: Mutex::new(State {
                view,
                found: None,
                failed,
            }),
            checking: Default::default(),
            checked: AtomicU64::new(0),
            restarting: AtomicBool::new(false),
        };
        let source = updates.source();
        updates.apply_app(
            &mut updates.state(),
            source.map(|source| source.map(|_| None)),
        );
        Arc::new(updates)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The `updates` part of `AppState`. Takes no lock of the hub's.
    pub fn view(&self) -> Value {
        serde_json::to_value(&self.state().view).unwrap_or_default()
    }

    fn edit(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state());
        self.publish();
    }

    fn publish(&self) {
        self.hub
            .broadcast("updates", json!({ "updates": self.view() }));
    }

    fn installed(&self) -> &str {
        self.install
            .as_ref()
            .map_or(env!("CARGO_PKG_VERSION"), |install| &install.version)
    }

    fn source(&self) -> anyhow::Result<Option<Source>> {
        Source::read(
            &self.home,
            self.options.repository.as_deref(),
            self.options.default_repository.as_deref(),
        )
    }

    /// The app's own row: `found` is the source's newest release, when one was looked for.
    /// There is no row while no source is configured.
    fn apply_app(
        &self,
        state: &mut State,
        found: anyhow::Result<Option<Option<(Source, Release)>>>,
    ) {
        if matches!(found, Ok(None)) && state.failed.is_none() {
            state.found = None;
            state.view.app = None;
            return;
        }
        let method = (cfg!(windows) && self.install.is_some()).then_some("zip");
        let installed = self.installed().to_string();
        let mut item = state.view.app.take().unwrap_or_default();
        item.installed = installed.clone();
        item.method = method;
        let error = match found {
            Ok(found) => {
                let found = found.flatten();
                let newer = found.as_ref().and_then(|(_, release)| {
                    version::newer(&installed, &release.version)?;
                    Some((release.version.clone(), release.url.clone()))
                });
                (item.available, item.url) = match newer {
                    Some((version, url)) => (Some(version), url),
                    None => (None, None),
                };
                if found.is_some() {
                    state.found = found;
                }
                None
            }
            Err(error) => {
                (item.available, item.url) = (None, None);
                Some(format!("確認に失敗しました: {}", said(&error)))
            }
        };
        if item.phase == Phase::Idle {
            item.error = state.failed.clone().or(error);
        }
        state.view.app = Some(item);
    }

    async fn check_app(&self, client: &reqwest::Client) {
        let found = match self.source() {
            Ok(Some(source)) => release::latest(client, &source, self.install.is_some())
                .await
                .map(|release| Some(release.map(|release| (source, release)))),
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        };
        let mut state = self.state();
        // A release that is gone must not stay installable.
        if matches!(found, Ok(Some(None))) {
            state.found = None;
        }
        self.apply_app(&mut state, found);
    }

    /// There is no button for it: the app is built against one version of Codex (ad-codex's
    /// `CODEX_VERSION`), so a newer one is only announced.
    async fn check_codex(&self, client: &reqwest::Client) {
        let found = cli::npm_latest(client, &self.options.npm_registry, "@openai/codex").await;
        let item = &mut self.state().view.codex;
        (item.available, item.error) = match found {
            Ok(latest) => (
                version::newer(&item.installed, &latest).map(str::to_string),
                None,
            ),
            Err(error) => (None, Some(format!("確認に失敗しました: {}", said(&error)))),
        };
    }

    async fn latest_of(&self, client: &reqwest::Client, cli: Cli) -> anyhow::Result<String> {
        match cli {
            Cli::Claude => claude::latest(client, &self.options.npm_registry).await,
            Cli::Agy => agy::latest(client, &self.options.agy_manifests).await,
        }
    }

    async fn check_cli(&self, client: &reqwest::Client, cli: Cli) {
        let Some(options) = &self.options.claude else {
            return;
        };
        let (installed, available, error) = match cli.installed(options).await {
            Err(error) => (
                None,
                None,
                Some(format!("バージョンを読めません: {}", said(&error))),
            ),
            // Not installed: nothing is asked of its publisher.
            Ok(None) => (None, None, None),
            Ok(Some(installed)) => match self.latest_of(client, cli).await {
                Ok(latest) => {
                    let newer = version::newer(&installed, &latest).map(str::to_string);
                    (Some(installed), newer, None)
                }
                Err(error) => (
                    Some(installed),
                    None,
                    Some(format!("確認に失敗しました: {}", said(&error))),
                ),
            },
        };
        let mut state = self.state();
        let item = cli.item(&mut state.view);
        // A program being replaced may not answer; the update says where it ends.
        if item.updating {
            return;
        }
        item.installed = installed;
        item.available = available;
        item.error = error;
    }

    /// `updates.check`: one item's failure leaves the others.
    pub async fn check(&self) -> Value {
        let seen = self.checked.load(Ordering::SeqCst);
        let _one = self.checking.lock().await;
        if self.checked.load(Ordering::SeqCst) != seen {
            return self.view();
        }
        self.edit(|state| state.view.checking = true);
        match release::client() {
            Ok(client) => {
                tokio::join!(
                    self.check_app(&client),
                    self.check_codex(&client),
                    self.check_cli(&client, Cli::Claude),
                    self.check_cli(&client, Cli::Agy),
                );
            }
            Err(error) => tracing::warn!("{error:#}"),
        }
        self.checked.fetch_add(1, Ordering::SeqCst);
        self.edit(|state| {
            state.view.checking = false;
            state.view.checked_at = Some(ad_core::now_ms());
        });
        self.view()
    }

    /// Checks shortly after the start and then every few hours. Started by the app only.
    pub async fn keep_checking(&self, closing: CancellationToken) {
        let mut wait = FIRST_CHECK;
        loop {
            tokio::select! {
                _ = closing.cancelled() => return,
                _ = tokio::time::sleep(wait) => {}
            }
            self.check().await;
            wait = CHECK_INTERVAL;
        }
    }

    /// `updates.updateClaude` and `updates.updateAgy`: runs the program's own updater, then
    /// reads the version again.
    pub async fn update_cli(&self, cli: Cli) -> Value {
        {
            let mut state = self.state();
            let item = cli.item(&mut state.view);
            if item.updating {
                drop(state);
                return self.view();
            }
            item.updating = true;
            item.error = None;
        }
        self.publish();
        let updated = async {
            let missing = || anyhow!("{} が見つかりません", cli.name());
            let options = self.options.claude.as_ref().ok_or_else(missing)?;
            if !cli.update(options).await? {
                return Err(missing());
            }
            cli.installed(options).await
        }
        .await;
        self.edit(|state| {
            let item = cli.item(&mut state.view);
            item.updating = false;
            match updated {
                Ok(installed) => {
                    item.installed = installed;
                    if let (Some(installed), Some(available)) = (&item.installed, &item.available)
                        && version::newer(installed, available).is_none()
                    {
                        item.available = None;
                    }
                }
                Err(error) => item.error = Some(format!("更新に失敗しました: {}", said(&error))),
            }
        });
        self.view()
    }

    fn handoff(&self, app: &App) -> apply::Handoff {
        apply::Handoff {
            port: self.port,
            token: app.token.clone(),
            windows: app.hub.count(),
            at: 0,
        }
    }

    /// `updates.installApp`: downloads the release and hands over to the applier, which
    /// replaces the install once this server has ended. A failure before that stays on the row.
    pub async fn install_app(&self, app: &Arc<App>) -> anyhow::Result<Value> {
        let (source, release) = {
            let mut state = self.state();
            let state = &mut *state;
            let Some(item) = &mut state.view.app else {
                bail!(NOTHING_TO_INSTALL);
            };
            if item.phase != Phase::Idle {
                return Ok(serde_json::to_value(&state.view)?);
            }
            if self.restarting.load(Ordering::SeqCst) {
                bail!(RESTARTING);
            }
            let found = state
                .found
                .clone()
                .filter(|(_, release)| item.available.as_ref() == Some(&release.version))
                .filter(|_| item.method.is_some())
                .context(NOTHING_TO_INSTALL)?;
            state.failed = None;
            item.error = None;
            item.phase = Phase::Downloading;
            found
        };
        self.publish();
        if let Err(error) = self.update_to(app, &source, &release).await {
            tracing::warn!("app update: {error:#}");
            self.edit(|state| {
                let message = format!("更新できませんでした: {}", said(&error));
                state.failed = Some(message.clone());
                if let Some(item) = &mut state.view.app {
                    item.phase = Phase::Idle;
                    item.error = Some(message);
                }
            });
        }
        Ok(self.view())
    }

    async fn update_to(
        &self,
        app: &Arc<App>,
        source: &Source,
        release: &Release,
    ) -> anyhow::Result<()> {
        let (Some(install), Some(program)) = (&self.install, &self.options.program) else {
            bail!(NOTHING_TO_INSTALL);
        };
        if app.busy() {
            bail!(BUSY);
        }
        let download = apply::Files::new(&self.home).download();
        let payload = release::prepare(&release::client()?, source, release, &download).await?;
        // A task may have started while the release downloaded.
        if app.busy() {
            bail!(BUSY);
        }
        let plan = apply::Plan {
            home: self.home.clone(),
            program: install.root.join(release::PROGRAM_NAME),
            args: self.options.args.clone(),
            pid: std::process::id(),
            from: install.version.clone(),
            to: release.version.clone(),
            handoff: self.handoff(app),
            replace: Some(apply::Replace {
                root: install.root.clone(),
                payload,
            }),
            fallback: None,
        };
        self.edit(|state| {
            if let Some(item) = &mut state.view.app {
                item.phase = Phase::Installing;
            }
        });
        start_applier(plan, program.clone()).await?;
        tracing::info!("updating to {}; the updater takes over", release.version);
        shut_down_soon(app);
        Ok(())
    }

    /// `app.restart`: rebuilds a source checkout's program and UI, then starts again on the
    /// same port and token, in the new program. Running tasks stop, and the user's own continue
    /// once it runs ([`resume`]). A failed build leaves this server running and says why.
    pub async fn restart(&self, app: &Arc<App>) -> anyhow::Result<()> {
        if self.options.args.iter().any(|arg| arg == "--dev") {
            bail!("開発サーバー（--dev）では使えません");
        }
        let program = self
            .options
            .program
            .clone()
            .context("この起動方法では再起動できません")?;
        {
            // Under the lock install_app takes, so that only one of them goes on.
            let state = self.state();
            let installing = state.view.app.as_ref();
            if installing.is_some_and(|item| item.phase != Phase::Idle) {
                bail!(UPDATING);
            }
            if self.restarting.swap(true, Ordering::SeqCst) {
                bail!(RESTARTING);
            }
        }
        let started = async {
            let mut next = program.clone();
            let mut running = program.clone();
            let mut fallback = None;
            if let Some(run) = &self.options.source {
                // Run from the build itself: cargo could not write over it, so it moves aside.
                let aside = if run.direct {
                    let file = run.program.clone();
                    let aside = tokio::task::spawn_blocking(move || source::Aside::take(&file))
                        .await
                        .context("今の版の本体を退避できません")??;
                    running = aside.running.clone();
                    Some(aside)
                } else {
                    None
                };
                // The program first: it takes longer and fails more often, and the UI the
                // running server serves changes only once it built.
                if let Err(error) = restart::build_server(&self.options.cargo, run).await {
                    if let Some(aside) = &aside {
                        aside.restore();
                    }
                    return Err(error);
                }
                let (home, current) = (self.home.clone(), running.clone());
                fallback = Some(
                    tokio::task::spawn_blocking(move || source::keep_previous(&home, &current))
                        .await
                        .context("今の版の本体を写せません")??,
                );
                next = run.program.clone();
            }
            if let Some(root) = restart::checkout(&self.web_dist) {
                restart::build_ui(&root).await?;
            }
            let installed = self.installed().to_string();
            let plan = apply::Plan {
                home: self.home.clone(),
                program: next,
                args: self.options.args.clone(),
                pid: std::process::id(),
                from: installed.clone(),
                to: installed,
                handoff: self.handoff(app),
                replace: None,
                fallback,
            };
            start_applier(plan, running).await
        }
        .await;
        match started {
            Ok(()) => {
                shut_down_soon(app);
                Ok(())
            }
            Err(error) => {
                tracing::warn!("restart: {error:#}");
                self.restarting.store(false, Ordering::SeqCst);
                Err(error)
            }
        }
    }
}

async fn start_applier(plan: apply::Plan, program: PathBuf) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || apply::start(&plan, &program))
        .await
        .context("更新用のプログラムを起動できません")?
}

/// After a moment for the reply, and for the windows to hear what is under way.
fn shut_down_soon(app: &Arc<App>) {
    let app = app.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Noted as the work stops, so that a turn that started during the build counts too.
        resume::record(&app);
        app.shutdown.cancel();
    });
}
