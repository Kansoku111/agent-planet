//! Servers over Streamable HTTP, inside the app: for tools that need the app's state (a
//! team's children, a task's subagents). The app mounts [`HttpHost::handle`] at
//! `/mcp/{id}` on its loopback listener.
//!
//! Each grant is one server instance with its own address and bearer token, so who is
//! calling comes from the app, never from the caller. Revoke it when its task ends.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ad_core::CancellationToken;
use bytes::Bytes;
use http::{Request, Response, StatusCode, header};
use http_body::Body;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt as _, Full};
use rmcp::transport::streamable_http_server::session::local::{LocalSessionManager, SessionConfig};
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};

use crate::ToolServer;
use crate::handler::McpHandler;
use crate::spec::{ServerSpec, Transport};

/// The path the app serves grants under.
pub const PATH_PREFIX: &str = "/mcp/";

/// rmcp closes a session after five idle minutes by default, which would cut a call that
/// waits for a child agent; a revoked grant closes its sessions at once anyway.
const SESSION_IDLE: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a revoked grant's sessions stay open, so that its cancelled calls can still
/// answer. Closed at once, the client would wait for the answer until its own timeout.
const CLOSE_AFTER: Duration = Duration::from_secs(2);

type Service = StreamableHttpService<McpHandler, LocalSessionManager>;

struct Grant {
    token: String,
    service: Service,
    /// Cancels the running calls.
    revoked: CancellationToken,
    /// Closes the sessions and their streams.
    sessions: CancellationToken,
}

/// One server a client can reach.
#[derive(Clone)]
pub struct HttpGrant {
    pub id: String,
    pub token: String,
}

// The token is a credential.
impl std::fmt::Debug for HttpGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpGrant").field("id", &self.id).finish()
    }
}

impl HttpGrant {
    pub fn path(&self) -> String {
        format!("{PATH_PREFIX}{}", self.id)
    }

    /// What a client needs to reach it; `base` is the app's address (`http://127.0.0.1:<port>`).
    pub fn spec(&self, name: impl Into<String>, base: &str) -> ServerSpec {
        ServerSpec::new(
            name,
            Transport::Http {
                url: format!("{}{}", base.trim_end_matches('/'), self.path()),
                headers: [(
                    header::AUTHORIZATION.as_str().to_string(),
                    format!("Bearer {}", self.token),
                )]
                .into(),
            },
        )
    }
}

pub struct HttpHost {
    grants: Mutex<HashMap<String, Arc<Grant>>>,
    shutdown: CancellationToken,
}

impl HttpHost {
    /// Cancelling `shutdown` closes every session (so that open streams do not hold up the
    /// app's exit).
    pub fn new(shutdown: CancellationToken) -> Self {
        HttpHost {
            grants: Mutex::default(),
            shutdown,
        }
    }

    fn grants(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Grant>>> {
        self.grants.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn grant(&self, server: Arc<dyn ToolServer>) -> anyhow::Result<HttpGrant> {
        let id = random_hex::<16>()?;
        let token = random_hex::<32>()?;
        let sessions = self.shutdown.child_token();
        let revoked = sessions.child_token();
        let mut session = SessionConfig::default();
        session.keep_alive = Some(SESSION_IDLE);
        let mut manager = LocalSessionManager::default();
        manager.session_config = session;
        let handler = McpHandler::new(server, revoked.clone());
        // The default allowed hosts are the loopback names, whatever the port.
        let config =
            StreamableHttpServerConfig::default().with_cancellation_token(sessions.clone());
        let service =
            StreamableHttpService::new(move || Ok(handler.clone()), Arc::new(manager), config);
        let grant = Grant {
            token: token.clone(),
            service,
            revoked,
            sessions,
        };
        self.grants().insert(id.clone(), Arc::new(grant));
        Ok(HttpGrant { id, token })
    }

    /// Ends the grant: later requests are refused, its running calls are cancelled, and
    /// its sessions close shortly after.
    pub fn revoke(&self, id: &str) -> bool {
        let Some(grant) = self.grants().remove(id) else {
            return false;
        };
        grant.revoked.cancel();
        let sessions = grant.sessions.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    tokio::time::sleep(CLOSE_AFTER).await;
                    sessions.cancel();
                });
            }
            Err(_) => sessions.cancel(),
        }
        true
    }

    /// Answers one request for `/mcp/{id}`.
    pub async fn handle<B>(
        &self,
        id: &str,
        request: Request<B>,
    ) -> Response<BoxBody<Bytes, Infallible>>
    where
        B: Body + Send + 'static,
        B::Error: std::fmt::Display,
        B::Data: Send + 'static,
    {
        // Browsers send `Origin`; MCP clients do not. A page must not reach the tools even
        // if it learned a token.
        if request.headers().contains_key(header::ORIGIN) {
            return refuse(StatusCode::FORBIDDEN);
        }
        let grant = self.grants().get(id).cloned();
        let given = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .unwrap_or_default();
        // An unknown id and a wrong token answer alike.
        match grant {
            Some(grant) if same(&grant.token, given) => grant.service.handle(request).await,
            _ => refuse(StatusCode::FORBIDDEN),
        }
    }
}

fn refuse(status: StatusCode) -> Response<BoxBody<Bytes, Infallible>> {
    let mut response = Response::new(Full::new(Bytes::from_static(b"forbidden")).boxed());
    *response.status_mut() = status;
    response
}

/// Compared without stopping at the first difference.
fn same(wanted: &str, given: &str) -> bool {
    wanted.len() == given.len()
        && wanted
            .bytes()
            .zip(given.bytes())
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0
}

fn random_hex<const N: usize>() -> anyhow::Result<String> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("no random numbers: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
