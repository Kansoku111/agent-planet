//! Browser sign-in with PKCE (the old app's `server/chatgpt-login.js`).
//!
//! [`ChatGptAuth::start_login`] listens on a loopback port and returns the URL
//! to open; [`LoginSession::finish`] waits for the callback, exchanges the code
//! and saves the credential. Opening the browser is the caller's job. The URL
//! can carry an ID token hint, so it must not be logged or broadcast.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ad_core::CancellationToken;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use super::oauth::{credential_from, store_error};
use super::{
    AuthError, ChatGptAuth, ChatGptCredential, ClientRegistration, SIWC_DYNAMIC_CLIENT_ID,
    SIWC_SCOPES,
};

#[derive(Clone, Debug)]
pub struct LoginOptions {
    /// Name shown when a new client is registered.
    pub agent_name: String,
    /// How long to wait for the browser.
    pub timeout: Duration,
}

impl Default for LoginOptions {
    fn default() -> Self {
        LoginOptions {
            agent_name: "Agent Planet".into(),
            timeout: Duration::from_secs(600),
        }
    }
}

/// A sign-in waiting for the browser. Dropping it closes the listener.
pub struct LoginSession {
    auth: ChatGptAuth,
    listener: TcpListener,
    authorize_url: String,
    redirect_uri: String,
    verifier: String,
    nonce: String,
    expected: Arc<Expected>,
    previous: Option<ChatGptCredential>,
    host_id: String,
    timeout: Duration,
}

/// What a callback must match.
struct Expected {
    state: String,
    client_id: String,
    consumed: AtomicBool,
}

struct Callback {
    code: String,
    client_id: String,
}

fn random(bytes: usize) -> Result<String, AuthError> {
    let mut buffer = vec![0u8; bytes];
    getrandom::fill(&mut buffer).map_err(|_| AuthError::Invalid("no secure random source"))?;
    Ok(URL_SAFE_NO_PAD.encode(buffer))
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |diff, (x, y)| diff | (x ^ y))
            == 0
}

impl ChatGptAuth {
    pub async fn start_login(&self, options: LoginOptions) -> Result<LoginSession, AuthError> {
        let store = &self.inner.store;
        let (host_id, registration) = {
            let _lock = store.lock().await.map_err(store_error)?;
            let mut registration = store.load_registration().await.map_err(store_error)?;
            let host_id = match registration.ext_agent_host_id.clone() {
                Some(id) => id,
                None => {
                    let id = format!("urn:uuid:{}", uuid::Uuid::new_v4());
                    registration.ext_agent_host_id = Some(id.clone());
                    store
                        .save_registration(&registration)
                        .await
                        .map_err(store_error)?;
                    id
                }
            };
            (host_id, registration)
        };
        let previous = store.load().await.map_err(store_error)?;
        let client_id = previous
            .as_ref()
            .map(|p| p.client_id.clone())
            .filter(|id| !id.is_empty())
            .or(registration.client_id)
            .unwrap_or_else(|| SIWC_DYNAMIC_CLIENT_ID.to_owned());
        let fresh = client_id == SIWC_DYNAMIC_CLIENT_ID;
        let state = random(32)?;
        let nonce = random(32)?;
        let verifier = random(64)?;

        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| AuthError::Network(e.to_string()))?;
        let port = listener
            .local_addr()
            .map_err(|e| AuthError::Network(e.to_string()))?
            .port();
        let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");

        let mut url = reqwest::Url::parse(&self.inner.endpoints.authorize_url())
            .map_err(|_| AuthError::Invalid("invalid issuer"))?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("client_id", &client_id)
                .append_pair("ext_agent_host_id", &host_id);
            if fresh {
                query.append_pair("agent_name_hint", &options.agent_name);
            } else if let Some(hint) = previous.as_ref().and_then(|p| p.id_token.as_deref()) {
                query.append_pair("id_token_hint", hint);
            }
            query
                .append_pair("response_type", "code")
                .append_pair("redirect_uri", &redirect_uri)
                .append_pair("scope", SIWC_SCOPES)
                .append_pair("resource", self.inner.endpoints.resource())
                .append_pair("state", &state)
                .append_pair("nonce", &nonce)
                .append_pair("code_challenge_method", "S256")
                .append_pair(
                    "code_challenge",
                    &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
                );
        }
        Ok(LoginSession {
            auth: self.clone(),
            listener,
            authorize_url: url.to_string(),
            redirect_uri,
            verifier,
            nonce,
            expected: Arc::new(Expected {
                state,
                client_id,
                consumed: AtomicBool::new(false),
            }),
            previous,
            host_id,
            timeout: options.timeout,
        })
    }
}

impl LoginSession {
    /// The page to open in the user's browser.
    pub fn authorize_url(&self) -> &str {
        &self.authorize_url
    }

    /// Waits for the browser, then saves and returns the credential. The
    /// previous credential stays untouched unless everything checks out.
    pub async fn finish(self, cancel: CancellationToken) -> Result<ChatGptCredential, AuthError> {
        let (sender, mut receiver) = mpsc::channel::<Result<Callback, AuthError>>(1);
        let deadline = tokio::time::sleep(self.timeout);
        tokio::pin!(deadline);
        let callback = loop {
            tokio::select! {
                _ = cancel.cancelled() => return Err(AuthError::Cancelled),
                _ = &mut deadline => return Err(AuthError::Invalid("sign-in timed out")),
                Some(result) = receiver.recv() => break result?,
                accepted = self.listener.accept() => {
                    // A failed accept concerns that one connection only.
                    if let Ok((socket, _)) = accepted {
                        tokio::spawn(serve(socket, self.expected.clone(), sender.clone()));
                    }
                }
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => Err(AuthError::Cancelled),
            result = self.complete(callback) => result,
        }
    }

    async fn complete(&self, callback: Callback) -> Result<ChatGptCredential, AuthError> {
        let store = &self.auth.inner.store;
        store
            .save_registration(&ClientRegistration {
                ext_agent_host_id: Some(self.host_id.clone()),
                client_id: Some(callback.client_id.clone()),
            })
            .await
            .map_err(store_error)?;
        let tokens = self
            .auth
            .token_request(&[
                ("grant_type", "authorization_code"),
                ("client_id", &callback.client_id),
                ("code", &callback.code),
                ("code_verifier", &self.verifier),
                ("redirect_uri", &self.redirect_uri),
            ])
            .await?;
        let id_token = tokens
            .id_token
            .clone()
            .ok_or(AuthError::Invalid("missing ID token"))?;
        let identity = self
            .auth
            .verify_id_token(
                &id_token,
                &callback.client_id,
                Some(&self.nonce),
                self.previous.as_ref(),
            )
            .await?;
        let _lock = store.lock().await.map_err(store_error)?;
        let current = store.load().await.map_err(store_error)?;
        if let Some(current) = current.filter(|c| !c.subject.is_empty()) {
            let unchanged = self.previous.as_ref().is_some_and(|previous| {
                previous.subject == current.subject && previous.client_id == current.client_id
            });
            if !unchanged {
                return Err(AuthError::Invalid(
                    "selected account changed during sign-in",
                ));
            }
        }
        let credential = credential_from(
            tokens,
            callback.client_id,
            Some(self.host_id.clone()),
            identity,
            self.previous.as_ref(),
        )?;
        store.save(&credential).await.map_err(store_error)?;
        Ok(credential)
    }
}

async fn read_head(socket: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut chunk = [0u8; 2048];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 || head.len() + read > 32 * 1024 {
            return None;
        }
        head.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(head).ok()
}

async fn serve(
    mut socket: TcpStream,
    expected: Arc<Expected>,
    sender: mpsc::Sender<Result<Callback, AuthError>>,
) {
    // A connection that never sends its request must not linger.
    let Ok(Some(head)) =
        tokio::time::timeout(Duration::from_secs(10), read_head(&mut socket)).await
    else {
        return;
    };
    let (status, body, outcome) = answer(&head, &expected);
    let response = format!(
        "HTTP/1.1 {status}\r\nCache-Control: no-store\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    // The browser gets its answer before the session (and the listener) ends.
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
    if let Some(outcome) = outcome {
        let _ = sender.send(outcome).await;
    }
}

type Outcome = Option<Result<Callback, AuthError>>;

fn answer(head: &str, expected: &Expected) -> (&'static str, &'static str, Outcome) {
    let mut parts = head.lines().next().unwrap_or_default().split(' ');
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let url = reqwest::Url::parse("http://127.0.0.1").and_then(|base| base.join(target));
    let Ok(url) = url else {
        return ("400 Bad Request", "Invalid request URL", None);
    };
    if url.path() != "/auth/callback" {
        return ("404 Not Found", "Not found", None);
    }
    let param = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    // Only a GET carrying this attempt's state answers it; anything else is
    // refused without consuming it.
    if method != "GET" || !param("state").is_some_and(|state| same(&state, &expected.state)) {
        return ("400 Bad Request", "Sign-in could not be verified", None);
    }
    if expected.consumed.swap(true, Ordering::SeqCst) {
        return ("409 Conflict", "Attempt already consumed", None);
    }
    if param("error").is_some() {
        let denied = AuthError::Invalid("authorization denied");
        return (
            "400 Bad Request",
            "Authorization was not completed",
            Some(Err(denied)),
        );
    }
    let fresh = expected.client_id == SIWC_DYNAMIC_CLIENT_ID;
    let issued = param("client_id").or_else(|| (!fresh).then(|| expected.client_id.clone()));
    let code = param("code").filter(|code| !code.is_empty());
    match (code, issued) {
        (Some(code), Some(client_id))
            if !client_id.is_empty()
                && client_id != SIWC_DYNAMIC_CLIENT_ID
                && (fresh || client_id == expected.client_id) =>
        {
            (
                "200 OK",
                "Authorization received. Return to Agent Planet for validation status. You may close this tab.",
                Some(Ok(Callback { code, client_id })),
            )
        }
        _ => (
            "400 Bad Request",
            "Incomplete registration",
            Some(Err(AuthError::Invalid("client mismatch"))),
        ),
    }
}
