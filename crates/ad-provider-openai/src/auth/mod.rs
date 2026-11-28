//! Credentials. This crate never stores them: the caller implements
//! [`CredentialStore`] for the ChatGPT sign-in and [`ApiKeySource`] for API
//! keys. What happens here is the OAuth traffic of the old app's
//! `server/siwc-client.js` (official "Sign in with ChatGPT" public client).

mod login;
mod oauth;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use login::{LoginOptions, LoginSession};
pub(crate) use oauth::http_client;
pub use oauth::{AuthEndpoints, ChatGptAuth};

use crate::error::{ErrorKind, ProviderError};

pub const SIWC_ISSUER: &str = "https://auth.openai.com";
pub const SIWC_SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// Without this scope the sign-in cannot spend the ChatGPT plan.
pub const SIWC_PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
/// The client id that asks the issuer to register a new client.
pub const SIWC_DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";

/// The saved ChatGPT sign-in. The field names are those of the old app's
/// `agent-desk/chatgpt-siwc` grant. Never copy that grant silently: the issuer
/// rotates the refresh token, so two apps sharing one would sign each other
/// out; signing in again is preferred (docs/spec/data-formats.md 4.2).
///
/// Signing out
/// keeps the identity and clears the three tokens.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ChatGptCredential {
    pub issuer: String,
    pub subject: String,
    #[serde(default)]
    pub email: Option<String>,
    pub client_id: String,
    #[serde(default)]
    pub ext_agent_host_id: Option<String>,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub expires_in: Option<f64>,
    /// RFC 3339.
    #[serde(default)]
    pub saved_at: Option<String>,
    /// RFC 3339.
    #[serde(default)]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_refresh_at: Option<Value>,
    #[serde(default)]
    pub scopes: Vec<String>,
}

impl ChatGptCredential {
    pub fn expires_at_ms(&self) -> Option<i64> {
        let text = self.expires_at.as_deref()?;
        chrono::DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|t| t.timestamp_millis())
    }

    pub fn plan_enabled(&self) -> bool {
        self.scopes.iter().any(|s| s == SIWC_PLAN_SCOPE)
    }

    /// A copy without tokens (signed out or the refresh token was rejected).
    pub fn without_tokens(&self) -> Self {
        ChatGptCredential {
            access_token: None,
            refresh_token: None,
            id_token: None,
            ..self.clone()
        }
    }

    /// Who a kept WebSocket connection belongs to. A refresh keeps the id
    /// token's sign-in time (`auth_time`) and only a new sign-in, where another
    /// workspace could be chosen, changes it: a refresh reuses the connection
    /// (and its prompt cache), a new sign-in does not. Read only to compare;
    /// the token was verified before it was stored.
    pub(crate) fn account_key(&self) -> Option<String> {
        use base64::Engine as _;
        if self.subject.is_empty() {
            return None;
        }
        let signed_in = self
            .id_token
            .as_deref()
            .and_then(|token| token.split('.').nth(1))
            .and_then(|part| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(part.trim_end_matches('='))
                    .ok()
            })
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|claims| claims.get("auth_time").map(|v| v.to_string()))
            .unwrap_or_default();
        Some(format!("{} {} {signed_in}", self.issuer, self.subject))
    }
}

impl fmt::Debug for ChatGptCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redact = |value: &Option<String>| value.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("ChatGptCredential")
            .field("client_id", &self.client_id)
            .field("access_token", &redact(&self.access_token))
            .field("refresh_token", &redact(&self.refresh_token))
            .field("id_token", &redact(&self.id_token))
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

/// What a sign-in reuses even after signing out (the old app's
/// `agent-desk/chatgpt-host` and `agent-desk/chatgpt-registration` records).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ClientRegistration {
    /// `urn:uuid:…`, created once per installation.
    #[serde(default)]
    pub ext_agent_host_id: Option<String>,
    /// The client id the issuer registered.
    #[serde(default)]
    pub client_id: Option<String>,
}

/// Released when dropped.
pub type StoreLock = Box<dyn Send + Sync>;

/// Where the ChatGPT sign-in is kept. Implemented by the caller; the values are
/// secrets and must be stored with owner-only access.
#[async_trait]
pub trait CredentialStore: Send + Sync {
    /// The saved sign-in, if any. Read before every request, so that a sign-in
    /// or sign-out elsewhere takes effect at once.
    async fn load(&self) -> anyhow::Result<Option<ChatGptCredential>>;
    async fn save(&self, credential: &ChatGptCredential) -> anyhow::Result<()>;
    async fn load_registration(&self) -> anyhow::Result<ClientRegistration>;
    async fn save_registration(&self, registration: &ClientRegistration) -> anyhow::Result<()>;
    /// Held around a token refresh, a sign-in commit and a sign-out. The issuer
    /// rotates the refresh token, so processes sharing one store must lock
    /// across processes here. [`ChatGptAuth`] already serializes within one
    /// instance, so a single-process store can keep this default.
    async fn lock(&self) -> anyhow::Result<StoreLock> {
        Ok(Box::new(()))
    }
}

/// Keeps the sign-in in memory only (tests and tools).
#[derive(Default)]
pub struct MemoryCredentialStore {
    state: std::sync::Mutex<(Option<ChatGptCredential>, ClientRegistration)>,
}

impl MemoryCredentialStore {
    pub fn new(credential: Option<ChatGptCredential>) -> Self {
        MemoryCredentialStore {
            state: std::sync::Mutex::new((credential, ClientRegistration::default())),
        }
    }

    pub fn credential(&self) -> Option<ChatGptCredential> {
        self.state.lock().unwrap().0.clone()
    }
}

#[async_trait]
impl CredentialStore for MemoryCredentialStore {
    async fn load(&self) -> anyhow::Result<Option<ChatGptCredential>> {
        Ok(self.credential())
    }
    async fn save(&self, credential: &ChatGptCredential) -> anyhow::Result<()> {
        self.state.lock().unwrap().0 = Some(credential.clone());
        Ok(())
    }
    async fn load_registration(&self) -> anyhow::Result<ClientRegistration> {
        Ok(self.state.lock().unwrap().1.clone())
    }
    async fn save_registration(&self, registration: &ClientRegistration) -> anyhow::Result<()> {
        self.state.lock().unwrap().1 = registration.clone();
        Ok(())
    }
}

/// The OpenAI API key (pay per use), read before every request.
#[async_trait]
pub trait ApiKeySource: Send + Sync {
    async fn api_key(&self) -> anyhow::Result<Option<String>>;
}

/// A fixed key.
pub struct StaticApiKey(String);

impl StaticApiKey {
    pub fn new(key: impl Into<String>) -> Arc<Self> {
        Arc::new(StaticApiKey(key.into()))
    }
}

#[async_trait]
impl ApiKeySource for StaticApiKey {
    async fn api_key(&self) -> anyhow::Result<Option<String>> {
        Ok(Some(self.0.clone()))
    }
}

/// Failures of the sign-in itself. Messages never contain token responses.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("ChatGPT: sign in again (official) in Settings → Accounts")]
    SignInRequired,
    #[error("ChatGPT plan usage not enabled; authorize it in Settings → Accounts")]
    PlanNotEnabled,
    /// The token endpoint refused; `code` is its OAuth error code.
    #[error("ChatGPT token HTTP {status}: {code}")]
    Token { status: u16, code: String },
    #[error("ChatGPT sign-in: {0}")]
    Invalid(&'static str),
    #[error("ChatGPT sign-in cancelled")]
    Cancelled,
    #[error("ChatGPT sign-in: network error: {0}")]
    Network(String),
    #[error("ChatGPT sign-in: credential store: {0}")]
    Store(String),
}

impl AuthError {
    pub(crate) fn to_provider_error(&self) -> ProviderError {
        let kind = match self {
            AuthError::Network(_) => ErrorKind::Transport,
            AuthError::Token { status, .. } if *status >= 500 => ErrorKind::Server,
            AuthError::Token { status: 429, .. } => ErrorKind::RateLimit,
            AuthError::Cancelled => ErrorKind::Aborted,
            AuthError::Store(_) => ErrorKind::Other,
            _ => ErrorKind::Auth,
        };
        ProviderError::new(kind, self.to_string())
    }
}

pub(crate) const TOKEN_TIMEOUT: Duration = Duration::from_secs(30);
