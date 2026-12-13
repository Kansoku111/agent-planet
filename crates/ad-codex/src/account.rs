//! The Codex sign-in (GP and image generation), on the account server. The sign-in files stay
//! in `codex-home/`; Agent Planet never reads them. It is separate from the ChatGPT (SIWC)
//! sign-in of ordinary tasks.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use anyhow::Context as _;
use serde::Serialize;
use serde_json::{Value, json};

use crate::server::{AppServer, Handler, Options};

/// The old app's value: a sign-in left waiting is cancelled.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

const INCOMPLETE: &str = "Codex sign-in did not complete; retry sign-in.";
const FAILED: &str = "Codex sign-in failed; try the device-code fallback.";

/// `accounts.codex` as the windows see it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Account {
    #[serde(rename = "signedIn")]
    pub signed_in: bool,
    pub email: Option<String>,
    pub plan: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum LoginState {
    #[default]
    Idle,
    Starting,
    /// Waiting for the browser page the app opened.
    Browser,
    Device {
        user_code: String,
        verification_uri: String,
    },
    Done,
    Error(&'static str),
}

impl LoginState {
    pub fn to_json(&self) -> Value {
        match self {
            LoginState::Idle => json!({ "phase": "idle" }),
            LoginState::Starting => json!({ "phase": "starting" }),
            LoginState::Browser => json!({ "phase": "browser" }),
            LoginState::Device {
                user_code,
                verification_uri,
            } => {
                json!({ "phase": "device", "userCode": user_code, "verificationUri": verification_uri })
            }
            LoginState::Done => json!({ "phase": "done" }),
            LoginState::Error(message) => json!({ "phase": "error", "message": message }),
        }
    }

    fn waiting(&self) -> bool {
        matches!(
            self,
            LoginState::Starting | LoginState::Browser | LoginState::Device { .. }
        )
    }
}

/// What the account service reports. Must not call back into it.
pub trait AccountSink: Send + Sync + 'static {
    /// After every read of the account, changed or not.
    fn account(&self, account: &Account);
    fn login(&self, state: &LoginState);
    /// An `account/rateLimits/updated` notification.
    fn rate_limits(&self, params: &Value);
}

/// Opens a sign-in page. The URL can carry sign-in state, so it is never logged.
pub type OpenUrl = Arc<dyn Fn(&str) -> anyhow::Result<()> + Send + Sync>;

#[derive(Default)]
struct Data {
    account: Account,
    login: LoginState,
    /// Codex's ID of the sign-in waiting.
    login_id: Option<String>,
    /// Names the one sign-in attempt that counts.
    attempt: u64,
}

pub struct AccountService {
    pub server: Arc<AppServer>,
    data: Mutex<Data>,
    sink: Arc<dyn AccountSink>,
    open_url: OpenUrl,
    login_timeout: Duration,
    this: Weak<AccountService>,
}

struct ServerSide(Weak<AccountService>);

impl Handler for ServerSide {
    fn notification(&self, method: &str, params: &Value) {
        if let Some(service) = self.0.upgrade() {
            service.notification(method, params);
        }
    }

    fn stopped(&self, _error: &str, idle: bool) {
        if let Some(service) = self.0.upgrade() {
            service.stopped(idle);
        }
    }
}

impl AccountService {
    pub fn new(
        options: Options,
        sink: Arc<dyn AccountSink>,
        open_url: OpenUrl,
        login_timeout: Duration,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this| AccountService {
            server: AppServer::new(options, Arc::new(ServerSide(this.clone()))),
            data: Mutex::default(),
            sink,
            open_url,
            login_timeout,
            this: this.clone(),
        })
    }

    fn data(&self) -> MutexGuard<'_, Data> {
        self.data.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The last account read.
    pub fn current(&self) -> Account {
        self.data().account.clone()
    }

    pub fn login_state(&self) -> LoginState {
        self.data().login.clone()
    }

    fn set_login(&self, state: LoginState) {
        self.server.set_keep_alive(state.waiting());
        self.data().login = state.clone();
        self.sink.login(&state);
    }

    fn spawn_read(&self) {
        let Some(service) = self.this.upgrade() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = service.read().await {
                    tracing::warn!("cannot read the Codex account: {error}");
                }
            });
        }
    }

    fn notification(&self, method: &str, params: &Value) {
        match method {
            "account/login/completed" => {
                {
                    let mut data = self.data();
                    // A late answer about a cancelled or earlier sign-in changes nothing.
                    let other = matches!(
                        (&data.login_id, params["loginId"].as_str()),
                        (Some(ours), Some(theirs)) if ours != theirs
                    );
                    if other || !data.login.waiting() {
                        return;
                    }
                    data.login_id = None;
                    data.attempt += 1;
                }
                self.set_login(if params["success"] == true {
                    LoginState::Done
                } else {
                    LoginState::Error(INCOMPLETE)
                });
                self.spawn_read();
            }
            "account/updated" => self.spawn_read(),
            "account/rateLimits/updated" => self.sink.rate_limits(params),
            _ => {}
        }
    }

    fn stopped(&self, idle: bool) {
        // The process that waited for the browser is gone (the old app kept waiting until its
        // timeout).
        if !idle && self.data().login.waiting() {
            {
                let mut data = self.data();
                data.login_id = None;
                data.attempt += 1;
            }
            self.set_login(LoginState::Error(INCOMPLETE));
        }
    }

    /// Reads the account from Codex.
    pub async fn read(&self) -> anyhow::Result<Account> {
        let _lease = self.server.lease().await?;
        self.read_account(false).await
    }

    async fn read_account(&self, refresh_token: bool) -> anyhow::Result<Account> {
        let reply = self
            .server
            .request("account/read", json!({ "refreshToken": refresh_token }))
            .await?;
        let account = &reply["account"];
        let chatgpt = account["type"] == "chatgpt";
        let text = |key: &str| account[key].as_str().map(str::to_string);
        let account = Account {
            signed_in: chatgpt,
            email: if chatgpt { text("email") } else { None },
            plan: text("planType"),
        };
        self.data().account = account.clone();
        self.sink.account(&account);
        Ok(account)
    }

    /// Starts a sign-in in the browser, or with a code to type on any device.
    pub async fn login(&self, device: bool) -> anyhow::Result<LoginState> {
        let _lease = self.server.lease().await?;
        self.cancel_login().await;
        let attempt = {
            let mut data = self.data();
            data.attempt += 1;
            data.attempt
        };
        self.set_login(LoginState::Starting);
        let kind = if device {
            "chatgptDeviceCode"
        } else {
            "chatgpt"
        };
        let result = self
            .server
            .request("account/login/start", json!({ "type": kind }))
            .await;
        let outcome = match result {
            Ok(reply) => self.waiting_for(attempt, &reply).await,
            Err(error) => Err(error),
        };
        match outcome {
            Ok(state) => Ok(state),
            Err(error) => {
                if self.data().attempt == attempt {
                    self.data().login_id = None;
                    self.set_login(LoginState::Error(FAILED));
                }
                Err(error)
            }
        }
    }

    /// Codex answered the start: shows the code or opens the page.
    async fn waiting_for(&self, attempt: u64, reply: &Value) -> anyhow::Result<LoginState> {
        let login_id = reply["loginId"].as_str().map(str::to_string);
        if self.data().attempt != attempt {
            // Cancelled or replaced while Codex was answering.
            if let Some(login_id) = login_id {
                self.cancel_in_codex(login_id).await;
            }
            return Ok(self.login_state());
        }
        self.data().login_id = login_id.clone();
        let state = if reply["type"] == "chatgptDeviceCode" {
            LoginState::Device {
                user_code: reply["userCode"].as_str().unwrap_or("").to_string(),
                verification_uri: reply["verificationUrl"].as_str().unwrap_or("").to_string(),
            }
        } else {
            LoginState::Browser
        };
        self.set_login(state.clone());
        let page = reply["authUrl"]
            .as_str()
            .or_else(|| reply["verificationUrl"].as_str())
            .context("Codex did not say where to sign in")?;
        (self.open_url)(page)?;
        let (service, timeout) = (self.this.clone(), self.login_timeout);
        tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            if let Some(service) = service.upgrade()
                && service.data().attempt == attempt
            {
                service.cancel_login().await;
            }
        });
        Ok(state)
    }

    async fn cancel_in_codex(&self, login_id: String) {
        if let Err(error) = self
            .server
            .request("account/login/cancel", json!({ "loginId": login_id }))
            .await
        {
            tracing::warn!("cannot cancel the Codex sign-in: {error}");
        }
    }

    /// Ends the sign-in that is waiting, if any.
    pub async fn cancel_login(&self) {
        let login_id = {
            let mut data = self.data();
            data.attempt += 1;
            data.login_id.take()
        };
        if let Some(login_id) = login_id
            && self.server.running()
        {
            self.cancel_in_codex(login_id).await;
        }
        self.set_login(LoginState::Idle);
    }

    pub async fn logout(&self) -> anyhow::Result<Account> {
        let _lease = self.server.lease().await?;
        self.cancel_login().await;
        self.server.request("account/logout", Value::Null).await?;
        self.read().await
    }

    /// The raw usage limits; `None` when not signed in.
    pub async fn rate_limits(&self) -> anyhow::Result<Option<Value>> {
        let _lease = self.server.lease().await?;
        // account/read can still report a signed-in account when the usage endpoint
        // rejects its access token. Only Codex owns the refresh token.
        let result = match self.read_limits(false).await {
            Err(error) if unauthorized(&error) => self.read_limits(true).await,
            result => result,
        };
        // The RPC error may contain the entire HTTP body. Keep it out of the log.
        result.context("Codex usage request failed")
    }

    async fn read_limits(&self, refresh_token: bool) -> anyhow::Result<Option<Value>> {
        if !self.read_account(refresh_token).await?.signed_in {
            return Ok(None);
        }
        self.server
            .request("account/rateLimits/read", Value::Null)
            .await
            .map(Some)
    }
}

// Codex includes the HTTP status in the RPC message, not the JSON-RPC error code.
fn unauthorized(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.contains("401 Unauthorized") || message.contains("\"token_expired\"")
}
