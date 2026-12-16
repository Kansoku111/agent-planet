//! GP: tasks run by the bundled Codex app-server, the Codex sign-in and its usage limits, and
//! image generation. See the crate's README.

pub mod account;
pub mod home;
pub mod images;
pub mod input;
pub mod install;
pub mod items;
pub mod limits;
pub mod models;
pub mod runner;
pub mod server;
pub mod store;
mod timing;
pub mod usage;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use anyhow::bail;
use serde_json::Value;

pub use account::{Account, AccountService, LoginState, OpenUrl};
pub use images::Images;
pub use input::{Image, Skill};
pub use install::{CODEX_VERSION, Program};
pub use models::Model;
pub use runner::{Forked, NewTask, Patch, Runner};
pub use server::ProgramSource;
pub use usage::Price;

use account::AccountSink;
use home::Runtime;
use runner::RunnerOptions;

/// How long the usage limits wait for more finished turns before they are read again.
const USAGE_DEBOUNCE: Duration = Duration::from_millis(1500);

/// What GP tells the app. Must not call back into GP.
#[derive(Clone, Debug)]
pub enum Event {
    Runner(runner::Event),
    /// After every read of the Codex account.
    Account(Account),
    Login(LoginState),
    /// `chatgptUsage` in web/src/types.ts.
    Usage(Value),
}

pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

/// How long things may take; the defaults are the old app's.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub idle: Duration,
    pub request_timeout: Duration,
    pub stop_timeout: Duration,
    pub login_timeout: Duration,
    pub image_timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            idle: server::IDLE_AFTER,
            request_timeout: server::REQUEST_TIMEOUT,
            stop_timeout: runner::STOP_TIMEOUT,
            login_timeout: account::LOGIN_TIMEOUT,
            image_timeout: images::TURN_TIMEOUT,
        }
    }
}

pub struct Options {
    /// The data folder; `CODEX_HOME` is `codex-home/` inside it.
    pub data_home: PathBuf,
    pub attachments: PathBuf,
    /// The work server's folder ("My PC").
    pub work_cwd: PathBuf,
    pub program: ProgramSource,
    pub open_url: OpenUrl,
    /// The user's custom instructions for Codex, for one task.
    pub instructions: runner::Instructions,
    pub price: Price,
    /// MCP servers whose tool calls need no approval (Agent Planet's own).
    pub trusted_mcp: Vec<String>,
    /// Developer instructions added to a task that mounts the named MCP server.
    pub mcp_guidance: Vec<(String, String)>,
    pub sink: Sink,
    pub timing: Timing,
}

#[derive(Default)]
struct Shared {
    limits: limits::Tracker,
    /// The last `chatgptUsage`; null until read.
    usage: Value,
    /// `(signed in, email)` of the last account read.
    identity: Option<(bool, Option<String>)>,
    /// Names the one delayed usage read that counts.
    usage_epoch: u64,
}

pub struct Gp {
    pub runner: Arc<Runner>,
    pub account: Arc<AccountService>,
    pub images: Images,
    codex_home: PathBuf,
    shared: Mutex<Shared>,
    /// Startup, manual and post-turn reads must not rotate the same token concurrently.
    usage_read: tokio::sync::Mutex<()>,
    /// One account change is handled at a time.
    account_change: tokio::sync::Mutex<()>,
    sink: Sink,
    this: Weak<Gp>,
}

struct FromAccount {
    gp: Weak<Gp>,
}

impl AccountSink for FromAccount {
    fn account(&self, account: &Account) {
        if let Some(gp) = self.gp.upgrade() {
            gp.account_read(account);
        }
    }

    fn login(&self, state: &LoginState) {
        if let Some(gp) = self.gp.upgrade() {
            (gp.sink)(Event::Login(state.clone()));
            if *state == LoginState::Done {
                gp.spawn(|gp| async move {
                    gp.refresh_usage().await;
                });
            }
        }
    }

    fn rate_limits(&self, params: &Value) {
        if let Some(gp) = self.gp.upgrade() {
            let usage = {
                let mut shared = gp.shared();
                let usage = shared.limits.update(params, now());
                if let Some(usage) = &usage {
                    shared.usage = usage.clone();
                }
                usage
            };
            if let Some(usage) = usage {
                (gp.sink)(Event::Usage(usage));
            }
        }
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Gp {
    /// Loads the saved GP tasks. Starts no process.
    pub fn open(options: Options) -> anyhow::Result<Arc<Self>> {
        let codex_home = options.data_home.join("codex-home");
        let server = |runtime| server::Options {
            runtime,
            home: codex_home.clone(),
            work_cwd: options.work_cwd.clone(),
            program: options.program.clone(),
            idle: options.timing.idle,
            request_timeout: options.timing.request_timeout,
        };
        let sink = options.sink.clone();
        let runner = Runner::open(RunnerOptions {
            data_home: options.data_home.clone(),
            attachments: options.attachments.clone(),
            server: server(Runtime::Work),
            sink: Arc::new(move |event| sink(Event::Runner(event))),
            instructions: options.instructions.clone(),
            price: options.price.clone(),
            trusted_mcp: options.trusted_mcp.clone(),
            mcp_guidance: options.mcp_guidance.clone(),
            stop_timeout: options.timing.stop_timeout,
        })?;
        let account_server = server(Runtime::Account);
        Ok(Arc::new_cyclic(|this: &Weak<Gp>| {
            let account = AccountService::new(
                account_server,
                Arc::new(FromAccount { gp: this.clone() }),
                options.open_url.clone(),
                options.timing.login_timeout,
            );
            Gp {
                runner,
                images: Images::new(account.clone(), options.timing.image_timeout),
                account,
                codex_home,
                shared: Mutex::default(),
                usage_read: tokio::sync::Mutex::new(()),
                account_change: tokio::sync::Mutex::new(()),
                sink: options.sink.clone(),
                this: this.clone(),
            }
        }))
    }

    fn shared(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn spawn<F>(&self, work: impl FnOnce(Arc<Gp>) -> F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Some(gp) = self.this.upgrade()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(work(gp));
        }
    }

    /// Whether the user has signed in to Codex before. Only the file's presence is looked at.
    fn signed_in_before(&self) -> bool {
        self.codex_home.join("auth.json").is_file()
    }

    /// Reads the account and the usage limits in the background. Without an earlier sign-in
    /// there is nothing to read, and Codex is not started.
    pub fn start(&self) {
        if self.signed_in_before() {
            self.spawn(|gp| async move {
                gp.refresh_usage().await;
            });
        } else {
            self.shared().usage = serde_json::json!({ "status": "signed-out" });
        }
    }

    /// The account may have changed: the models are the account's, and the work server must
    /// read the sign-in again.
    fn account_read(&self, account: &Account) {
        (self.sink)(Event::Account(account.clone()));
        let identity = (account.signed_in, account.email.clone());
        {
            let mut shared = self.shared();
            if shared.identity.as_ref() == Some(&identity) {
                return;
            }
            shared.identity = Some(identity);
        }
        self.runner.invalidate_models();
        let signed_in = account.signed_in;
        self.spawn(|gp| async move {
            let _one = gp.account_change.lock().await;
            if gp.runner.busy() {
                return;
            }
            gp.runner.server.stop().await;
            if signed_in && let Err(error) = gp.runner.models(true).await {
                tracing::warn!("Codex models: {error:#}");
            }
        });
    }

    /// Whether a GP turn is running. Images are not counted, as in the old app: the turn
    /// that asked for one is.
    pub fn busy(&self) -> bool {
        self.runner.busy()
    }

    pub async fn login(&self, device: bool) -> anyhow::Result<LoginState> {
        if self.runner.busy() {
            bail!("Codex の作業を停止してからサインインしてください");
        }
        self.account.login(device).await
    }

    pub async fn logout(&self) -> anyhow::Result<()> {
        if self.runner.busy() {
            bail!("Codex の作業を停止してからサインアウトしてください");
        }
        self.account.logout().await?;
        self.refresh_usage().await;
        Ok(())
    }

    /// The last usage limits; null until read.
    pub fn usage(&self) -> Value {
        self.shared().usage.clone()
    }

    pub async fn refresh_usage(&self) -> Value {
        let _one = self.usage_read.lock().await;
        let reply = self.account.rate_limits().await;
        let usage = {
            let mut shared = self.shared();
            let usage = shared.limits.read(reply, now());
            shared.usage = usage.clone();
            usage
        };
        (self.sink)(Event::Usage(usage.clone()));
        usage
    }

    /// The usage limits, read again when older than `max_age`.
    pub async fn usage_within(&self, max_age: Duration) -> Value {
        let current = self.usage();
        // Without any sign-in there is nothing to ask, and Codex is not started for it.
        if current["status"] == "signed-out"
            && !self.signed_in_before()
            && !self.account.current().signed_in
        {
            return current;
        }
        let fresh = current["fetchedAt"]
            .as_i64()
            .is_some_and(|at| now().saturating_sub(at) < max_age.as_millis() as i64);
        if fresh {
            current
        } else {
            self.refresh_usage().await
        }
    }

    /// An ordinary task's turn ended: it may have drawn images on the Codex account.
    pub fn ordinary_turn_ended(&self) {
        if !self.account.current().signed_in {
            return;
        }
        let epoch = {
            let mut shared = self.shared();
            shared.usage_epoch += 1;
            shared.usage_epoch
        };
        self.spawn(|gp| async move {
            tokio::time::sleep(USAGE_DEBOUNCE).await;
            if gp.shared().usage_epoch == epoch {
                gp.refresh_usage().await;
            }
        });
    }

    /// Stops every turn and both processes.
    pub async fn shutdown(&self) {
        self.runner.shutdown().await;
        self.runner.server.close().await;
        self.account.server.close().await;
    }
}
