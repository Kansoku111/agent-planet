//! ChatGPT Responses over WebSocket (the old app's `server/siwc-socket.js`).
//!
//! Same resource, token, billing and body as HTTP, with the full input every
//! time. The difference is the prompt cache: it is only certain within one open
//! connection, so each session keeps its own and gives it up reluctantly.
//! `previous_response_id` is deliberately unused: it was measured no faster
//! than resending the input on an open socket, and it would let the service's
//! view of a conversation diverge from ours after a prune.
//!
//! Anything this transport cannot serve goes over HTTP instead, which is the
//! same endpoint and billing route.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
};

use super::http::retry_after;
use super::idle_error;
use crate::error::ProviderError;

const LABEL: &str = "SIWC";
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct SocketTimings {
    /// Measured handshakes take 0.6-1.1 s; slower than this, HTTP is better.
    pub connect: Duration,
    /// An open connection still hit the prompt cache after 35 idle minutes
    /// (probes 2026-11-15). Closing sooner resends the whole history uncached
    /// after every longer pause.
    pub idle_close: Duration,
    /// The service ends a connection at 60 minutes and fails the request that
    /// crosses it.
    pub max_age: Duration,
    /// No new connection for this long after one failed.
    pub cooldown: Duration,
    /// The first event took 0.06-0.6 s once sent. A socket left over from a
    /// sleep or a network change can look open and never answer.
    pub first_event: Duration,
}

impl Default for SocketTimings {
    fn default() -> Self {
        SocketTimings {
            connect: Duration::from_secs(5),
            idle_close: Duration::from_secs(35 * 60),
            max_age: Duration::from_secs(55 * 60),
            cooldown: Duration::from_secs(5 * 60),
            first_event: Duration::from_secs(20),
        }
    }
}

enum Command {
    Send {
        payload: String,
        events: mpsc::UnboundedSender<Inbound>,
    },
    /// The response is complete; start the idle countdown.
    Release,
}

enum Inbound {
    Sent,
    Frame(String),
    Closed(Option<u16>),
}

/// An open socket, owned by a task that keeps reading it: pings are only
/// answered while someone reads.
struct Connection {
    commands: mpsc::UnboundedSender<Command>,
    task: tokio::task::AbortHandle,
    /// The `authorization` value of the handshake.
    token: String,
    account: Option<String>,
    opened_at: Instant,
    alive: Arc<AtomicBool>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        // Terminates the socket at once.
        self.task.abort();
    }
}

struct Slot {
    id: u64,
    /// One response at a time.
    busy: bool,
    /// `None` while connecting.
    connection: Option<Connection>,
}

#[derive(Default)]
struct State {
    sessions: HashMap<String, Slot>,
    cool_until: Option<Instant>,
    /// A request body at least this large was refused as too big (close 1009).
    too_large: Option<usize>,
    next_id: u64,
}

pub(crate) struct SocketPool {
    state: Mutex<State>,
    timings: SocketTimings,
}

pub(crate) struct SocketRequest<'a> {
    /// The session that owns the connection.
    pub key: &'a str,
    pub url: &'a str,
    /// The full `authorization` value.
    pub authorization: &'a str,
    /// Who the token belongs to (`ChatGptCredential::account_key`).
    pub account: Option<String>,
    pub user_agent: &'a str,
    /// The `response.create` frame.
    pub payload: &'a str,
    pub idle: Duration,
}

pub(crate) enum Opened {
    Events(SocketEvents),
    UseHttp,
}

/// Removes the claimed slot unless the response takes it over, also when the
/// request is cancelled half-way.
struct Claim {
    pool: Arc<SocketPool>,
    key: String,
    id: u64,
    armed: bool,
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.armed {
            self.pool.remove(&self.key, self.id);
        }
    }
}

enum First {
    Event(Value),
    Closed(Option<u16>),
    Silent,
}

impl SocketPool {
    pub fn new(timings: SocketTimings) -> Arc<Self> {
        Arc::new(SocketPool {
            state: Mutex::default(),
            timings,
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn remove(&self, key: &str, id: u64) {
        let mut state = self.state();
        if state.sessions.get(key).is_some_and(|slot| slot.id == id) {
            state.sessions.remove(key);
        }
    }

    fn release(&self, key: &str, id: u64) {
        if let Some(slot) = self
            .state()
            .sessions
            .get_mut(key)
            .filter(|slot| slot.id == id)
        {
            slot.busy = false;
            if let Some(connection) = &slot.connection {
                let _ = connection.commands.send(Command::Release);
            }
        }
    }

    fn cool_down(&self) {
        self.state().cool_until = Some(Instant::now() + self.timings.cooldown);
    }

    pub fn close_session(&self, key: &str) {
        self.state().sessions.remove(key);
    }

    pub fn close_all(&self) {
        self.state().sessions.clear();
    }

    /// Sends one request; returns at its first event.
    pub async fn send(
        self: &Arc<Self>,
        request: SocketRequest<'_>,
    ) -> Result<Opened, ProviderError> {
        // Past this limit the whole request is a timeout; the caller's own
        // limit also covers connecting and writing.
        let started = Instant::now();
        let mut retried = false;
        loop {
            let (mut claim, reused) = {
                let mut state = self.state();
                if state
                    .too_large
                    .is_some_and(|limit| request.payload.len() >= limit)
                {
                    return Ok(Opened::UseHttp);
                }
                state.sessions.retain(|_, slot| {
                    slot.connection
                        .as_ref()
                        .is_none_or(|c| c.alive.load(Ordering::SeqCst))
                });
                if let Some(slot) = state.sessions.get(request.key) {
                    // An overlapping call in the same session goes over HTTP.
                    if slot.busy {
                        return Ok(Opened::UseHttp);
                    }
                    // The token is refreshed about hourly and the cache stays
                    // with the connection, so a refresh keeps it (an open
                    // connection kept serving after its handshake token
                    // expired); only another account or sign-in replaces it.
                    let replace = slot.connection.as_ref().is_none_or(|c| {
                        let changed = match (&request.account, &c.account) {
                            (Some(new), Some(old)) => new != old,
                            _ => c.token != request.authorization,
                        };
                        changed || c.opened_at.elapsed() >= self.timings.max_age
                    });
                    if replace {
                        state.sessions.remove(request.key);
                    }
                }
                let (id, reused) = match state.sessions.get_mut(request.key) {
                    Some(slot) => {
                        slot.busy = true;
                        (slot.id, true)
                    }
                    None => {
                        // A cooldown holds back new connections only: an open
                        // one still works and keeps its cache.
                        if state.cool_until.is_some_and(|until| Instant::now() < until) {
                            return Ok(Opened::UseHttp);
                        }
                        state.next_id += 1;
                        let id = state.next_id;
                        state.sessions.insert(
                            request.key.to_owned(),
                            Slot {
                                id,
                                busy: true,
                                connection: None,
                            },
                        );
                        (id, false)
                    }
                };
                (
                    Claim {
                        pool: self.clone(),
                        key: request.key.to_owned(),
                        id,
                        armed: true,
                    },
                    reused,
                )
            };

            if !reused {
                let connecting = connect(request.url, request.authorization, request.user_agent);
                let socket = match timeout(self.timings.connect.min(request.idle), connecting).await
                {
                    Ok(Ok(socket)) => socket,
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "ChatGPT WebSocket connection failed; using HTTP");
                        self.cool_down();
                        return Ok(Opened::UseHttp);
                    }
                    Err(_) => {
                        tracing::warn!("ChatGPT WebSocket connection timed out; using HTTP");
                        self.cool_down();
                        return Ok(Opened::UseHttp);
                    }
                };
                let (commands, receiver) = mpsc::unbounded_channel();
                let alive = Arc::new(AtomicBool::new(true));
                let task = tokio::spawn(run_connection(
                    socket,
                    receiver,
                    alive.clone(),
                    self.timings.idle_close,
                ));
                let connection = Connection {
                    commands,
                    task: task.abort_handle(),
                    token: request.authorization.to_owned(),
                    account: request.account.clone(),
                    opened_at: Instant::now(),
                    alive,
                };
                if let Some(slot) = self
                    .state()
                    .sessions
                    .get_mut(request.key)
                    .filter(|s| s.id == claim.id)
                {
                    slot.connection = Some(connection);
                }
            }

            // The slot may be gone if the pool was closed meanwhile.
            let Some((commands, handshake_token)) = self
                .state()
                .sessions
                .get(request.key)
                .filter(|slot| slot.id == claim.id)
                .and_then(|slot| slot.connection.as_ref())
                .map(|c| (c.commands.clone(), c.token.clone()))
            else {
                return Ok(Opened::UseHttp);
            };

            let (events, mut inbound) = mpsc::unbounded_channel();
            let first = match commands.send(Command::Send {
                payload: request.payload.to_owned(),
                events,
            }) {
                Ok(()) => {
                    self.first_event(&mut inbound, started, request.idle)
                        .await?
                }
                Err(_) => First::Closed(None),
            };
            match first {
                First::Event(event) if event["type"] == "error" => {
                    drop(claim);
                    if event["error"]["code"] == "websocket_connection_limit_reached" {
                        return Ok(Opened::UseHttp);
                    }
                    let status = event["status"].as_u64();
                    // A connection kept across a token refresh served after its
                    // handshake token expired, but that was observed, not
                    // documented: if the service refuses it, send once more on
                    // a connection opened with the current token.
                    if reused
                        && !retried
                        && handshake_token != request.authorization
                        && matches!(status, Some(401 | 403))
                    {
                        retried = true;
                        continue;
                    }
                    // HTTP repeats a truly invalid request's error, and serves
                    // one that only this transport rejects.
                    if status == Some(400) {
                        self.cool_down();
                        return Ok(Opened::UseHttp);
                    }
                    return Err(refused(&event));
                }
                First::Event(event) => {
                    claim.armed = false;
                    return Ok(Opened::Events(SocketEvents {
                        claim_pool: self.clone(),
                        key: claim.key.clone(),
                        id: claim.id,
                        inbound,
                        pending: Some(event),
                        settled: false,
                        idle: request.idle,
                    }));
                }
                First::Closed(code) => {
                    if code == Some(1009) {
                        let mut state = self.state();
                        let size = request.payload.len();
                        state.too_large =
                            Some(state.too_large.map_or(size, |limit| limit.min(size)));
                    } else if !reused {
                        // A reused socket may simply have gone stale; a new one
                        // failing says more.
                        self.cool_down();
                    }
                    return Ok(Opened::UseHttp);
                }
                First::Silent => {
                    if !reused {
                        self.cool_down();
                    }
                    return Ok(Opened::UseHttp);
                }
            }
        }
    }

    async fn first_event(
        &self,
        inbound: &mut mpsc::UnboundedReceiver<Inbound>,
        started: Instant,
        idle: Duration,
    ) -> Result<First, ProviderError> {
        // The silence limit starts once the request is written, so uploading a
        // long history is not mistaken for a dead socket.
        let mut deadline = started + idle;
        let mut written = false;
        loop {
            let Ok(message) = tokio::time::timeout_at(deadline, inbound.recv()).await else {
                if written && Instant::now() < started + idle {
                    return Ok(First::Silent);
                }
                return Err(idle_error(LABEL, idle));
            };
            match message {
                Some(Inbound::Sent) => {
                    written = true;
                    deadline = (Instant::now() + self.timings.first_event).min(started + idle);
                }
                Some(Inbound::Frame(text)) => {
                    if let Ok(event) = serde_json::from_str(&text) {
                        return Ok(First::Event(event));
                    }
                }
                Some(Inbound::Closed(code)) => return Ok(First::Closed(code)),
                None => return Ok(First::Closed(None)),
            }
        }
    }
}

/// A request the service refused over the socket, as the HTTP error it is.
fn refused(event: &Value) -> ProviderError {
    let status = event["status"]
        .as_u64()
        .filter(|s| (400..=599).contains(s))
        .unwrap_or(500) as u16;
    let error = match &event["error"] {
        Value::Null => json!({ "message": "SIWC WebSocket request failed" }),
        error => error.clone(),
    };
    let mut failure =
        ProviderError::from_http(LABEL, status, &json!({ "error": error }).to_string());
    failure.retry_after = retry_after(|name| {
        let headers = event["headers"].as_object()?;
        let value = headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))?
            .1;
        value
            .as_str()
            .map(str::to_owned)
            .or_else(|| value.is_number().then(|| value.to_string()))
    });
    failure
}

pub(crate) struct SocketEvents {
    claim_pool: Arc<SocketPool>,
    key: String,
    id: u64,
    inbound: mpsc::UnboundedReceiver<Inbound>,
    pending: Option<Value>,
    /// The connection was released or removed.
    settled: bool,
    idle: Duration,
}

impl SocketEvents {
    pub async fn next(&mut self) -> Result<Option<Value>, ProviderError> {
        let event = match self.pending.take() {
            Some(event) => event,
            None if self.settled => return Ok(None),
            None => loop {
                let message = timeout(self.idle, self.inbound.recv()).await;
                match message {
                    Err(_) => return Err(idle_error(LABEL, self.idle)),
                    Ok(Some(Inbound::Frame(text))) => {
                        if let Ok(event) = serde_json::from_str::<Value>(&text) {
                            break event;
                        }
                    }
                    Ok(Some(Inbound::Sent)) => {}
                    // Reported as the same retryable interruption as over HTTP.
                    Ok(Some(Inbound::Closed(_))) | Ok(None) => return Ok(None),
                }
            },
        };
        match event["type"].as_str() {
            Some("response.completed" | "response.failed" | "response.incomplete") => {
                self.settled = true;
                self.claim_pool.release(&self.key, self.id);
            }
            // The service drops the connection shortly after an error event.
            Some("error") => {
                self.settled = true;
                self.claim_pool.remove(&self.key, self.id);
            }
            _ => {}
        }
        Ok(Some(event))
    }
}

impl Drop for SocketEvents {
    fn drop(&mut self) {
        // A half-read response (cancel, timeout, bad data) leaves the socket
        // unusable.
        if !self.settled {
            self.claim_pool.remove(&self.key, self.id);
        }
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn tls_config() -> Result<Arc<rustls::ClientConfig>, String> {
    static CONFIG: LazyLock<Result<Arc<rustls::ClientConfig>, String>> = LazyLock::new(|| {
        let mut roots = rustls::RootCertStore::empty();
        for certificate in rustls_native_certs::load_native_certs().certs {
            // An unreadable certificate only removes itself.
            let _ = roots.add(certificate);
        }
        if roots.is_empty() {
            return Err("no trusted root certificates found".to_owned());
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Arc::new(config))
    });
    CONFIG.clone()
}

async fn connect(url: &str, authorization: &str, user_agent: &str) -> Result<Socket, String> {
    let mut request = url
        .into_client_request()
        .map_err(|error| error.to_string())?;
    let mut token = HeaderValue::from_str(authorization)
        .map_err(|_| "invalid authorization value".to_owned())?;
    token.set_sensitive(true);
    request.headers_mut().insert("authorization", token);
    let agent = HeaderValue::from_str(user_agent).map_err(|_| "invalid user agent".to_owned())?;
    request.headers_mut().insert("user-agent", agent);
    let connector = if url.starts_with("wss:") {
        Connector::Rustls(tls_config()?)
    } else {
        Connector::Plain
    };
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES));
    // Redirects are not followed, so the token cannot be carried elsewhere.
    let (socket, _) = connect_async_tls_with_config(request, Some(config), false, Some(connector))
        .await
        .map_err(|error| error.to_string())?;
    Ok(socket)
}

async fn run_connection(
    mut socket: Socket,
    mut commands: mpsc::UnboundedReceiver<Command>,
    alive: Arc<AtomicBool>,
    idle_close: Duration,
) {
    let mut active: Option<mpsc::UnboundedSender<Inbound>> = None;
    let mut idle_since = Some(Instant::now());
    let code = loop {
        let deadline = idle_since.unwrap_or_else(Instant::now) + idle_close;
        tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Send { payload, events }) => {
                    idle_since = None;
                    if socket.send(Message::text(payload)).await.is_err() {
                        let _ = events.send(Inbound::Closed(None));
                        break None;
                    }
                    let _ = events.send(Inbound::Sent);
                    active = Some(events);
                }
                Some(Command::Release) => {
                    active = None;
                    idle_since = Some(Instant::now());
                }
                None => break None,
            },
            message = socket.next() => {
                let frame = match message {
                    Some(Ok(Message::Text(text))) => text.as_str().to_owned(),
                    Some(Ok(Message::Binary(bytes))) => String::from_utf8_lossy(&bytes).into_owned(),
                    Some(Ok(Message::Close(frame))) => break frame.map(|f| u16::from(f.code)),
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => break None,
                };
                if let Some(events) = &active {
                    let _ = events.send(Inbound::Frame(frame));
                }
            }
            _ = tokio::time::sleep_until(deadline), if idle_since.is_some() => break None,
        }
    };
    alive.store(false, Ordering::SeqCst);
    if let Some(events) = active {
        let _ = events.send(Inbound::Closed(code));
    }
    let _ = timeout(Duration::from_secs(1), socket.close(None)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    /// The tests elsewhere speak plain `ws:`. This builds the TLS setup the
    /// real address needs and starts a handshake with a local peer, which has
    /// to end in an error rather than a missing-crypto-provider panic.
    #[tokio::test]
    async fn the_tls_setup_for_wss_works() {
        tls_config().expect("trusted roots and a crypto provider");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        });
        let url = format!("wss://{address}/v1/responses");
        let result = timeout(
            Duration::from_secs(10),
            connect(&url, "Bearer test", "test"),
        )
        .await
        .expect("the handshake ends");
        let Err(error) = result else {
            panic!("the peer does not speak TLS");
        };
        assert!(!error.contains("trusted root"), "{error}");
    }
}
