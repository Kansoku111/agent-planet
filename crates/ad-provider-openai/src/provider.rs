//! The two providers: an OpenAI API key (`openai`) and the ChatGPT
//! subscription (`openai-codex`). They never stand in for each other: a model
//! is only sent over the route its `provider` names.

use std::sync::Arc;
use std::time::Duration;

use ad_core::{CancellationToken, Context, ModelRef, Provider, StreamEvent, StreamOptions};
use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::auth::{ApiKeySource, ChatGptAuth};
use crate::error::{ErrorKind, ProviderError};
use crate::events::{Flow, Processor, label};
use crate::request::{PERSISTENT, Route, build_body, cache_key, last_deadline};
use crate::transport::{
    Events, IDLE_TIMEOUT, Opened, SocketPool, SocketRequest, SocketTimings, post,
};
use crate::url_policy::{OFFICIAL_RESOURCE, is_loopback_http};

pub const API_KEY_PROVIDER_ID: &str = "openai";
/// The old app's id for the ChatGPT subscription, kept for saved data.
pub const CHATGPT_PROVIDER_ID: &str = "openai-codex";
/// Set to `http` to keep ChatGPT requests off the WebSocket (comparison and
/// support).
pub const TRANSPORT_ENV: &str = "AGENT_DESK_SIWC_TRANSPORT";
const CHATGPT_USER_AGENT: &str = "Agent-Desk-SIWC/0.1";
const API_KEY_USER_AGENT: &str = "Agent-Desk/0.1";
/// What OpenAI reads the session id from.
const SESSION_HEADERS: [&str; 2] = ["session_id", "x-client-request-id"];
/// A longer wait the service asks for ends the turn instead of stalling it.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// The only sending again a provider does on its own: the service refused the
/// request before any reply began and said how long to wait. Every other
/// failure is the caller's to retry (the agent loop does, with its own
/// backoff), so the two counts do not multiply.
#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    pub max_retries: u32,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy { max_retries: 2 }
    }
}

impl RetryPolicy {
    /// For a caller that does all retrying itself.
    pub fn none() -> Self {
        RetryPolicy { max_retries: 0 }
    }

    /// The wait before retry number `retry` (from 1), or `None` to give up.
    pub fn delay(&self, retry: u32, retry_after: Option<Duration>) -> Option<Duration> {
        retry_after.filter(|wait| retry <= self.max_retries && *wait <= MAX_RETRY_AFTER)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// WebSocket for requests with a session, HTTP whenever it cannot serve.
    Auto,
    Http,
}

impl Transport {
    pub fn from_env() -> Self {
        match std::env::var(TRANSPORT_ENV) {
            Ok(value) if value == "http" => Transport::Http,
            _ => Transport::Auto,
        }
    }
}

#[derive(Clone)]
enum Credentials {
    ApiKey(Arc<dyn ApiKeySource>),
    ChatGpt(ChatGptAuth),
}

#[derive(Clone)]
struct Core {
    credentials: Credentials,
    base_url: String,
    http: reqwest::Client,
    retry: RetryPolicy,
    idle: Duration,
    /// The headers that carry the session id.
    session_headers: Vec<HeaderName>,
    /// Added to every request.
    extra_headers: HeaderMap,
    /// `None` for HTTP only.
    sockets: Option<Arc<SocketPool>>,
}

/// One request, ready to be sent any number of times.
struct Prepared {
    body: Value,
    session: Option<String>,
    /// The last `reasoning_deadline` item of the input (persistent reasoning).
    deadline: Option<Value>,
}

impl Core {
    fn new(credentials: Credentials, sockets: Option<Arc<SocketPool>>) -> anyhow::Result<Self> {
        Ok(Core {
            credentials,
            base_url: OFFICIAL_RESOURCE.to_owned(),
            http: crate::auth::http_client()?,
            retry: RetryPolicy::default(),
            idle: IDLE_TIMEOUT,
            session_headers: SESSION_HEADERS.map(HeaderName::from_static).to_vec(),
            extra_headers: HeaderMap::new(),
            sockets,
        })
    }

    fn route(&self) -> Route {
        match self.credentials {
            Credentials::ApiKey(_) => Route::ApiKey,
            Credentials::ChatGpt(_) => Route::ChatGpt,
        }
    }

    fn headers(
        &self,
        authorization: &str,
        user_agent: &'static str,
        session: Option<&str>,
    ) -> Result<HeaderMap, ProviderError> {
        let invalid = || {
            ProviderError::new(
                ErrorKind::Auth,
                "the credential contains characters a header cannot carry",
            )
        };
        let mut authorization = HeaderValue::from_str(authorization).map_err(|_| invalid())?;
        authorization.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", authorization);
        headers.insert("user-agent", HeaderValue::from_static(user_agent));
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        headers.insert("accept", HeaderValue::from_static("text/event-stream"));
        // Routes a session's requests to the same prompt cache.
        if let Some(session) = session.and_then(|s| HeaderValue::from_str(&cache_key(s)).ok()) {
            for name in &self.session_headers {
                headers.insert(name.clone(), session.clone());
            }
        }
        for (name, value) in &self.extra_headers {
            headers.insert(name.clone(), value.clone());
        }
        Ok(headers)
    }

    async fn open(&self, request: &Prepared) -> Result<Events, ProviderError> {
        let url = format!("{}/responses", self.base_url);
        let label = label(self.route());
        let session = request.session.as_deref();
        match &self.credentials {
            Credentials::ApiKey(keys) => {
                let key = keys.api_key().await.map_err(|error| {
                    ProviderError::new(
                        ErrorKind::Auth,
                        format!("OpenAI API key unavailable: {error}"),
                    )
                })?;
                let key = key.filter(|key| !key.trim().is_empty()).ok_or_else(|| {
                    ProviderError::new(ErrorKind::Auth, "OpenAI API key is not set")
                })?;
                let headers = self.headers(
                    &format!("Bearer {}", key.trim()),
                    API_KEY_USER_AGENT,
                    session,
                )?;
                let events = post(
                    &self.http,
                    &url,
                    headers,
                    request.body.to_string(),
                    self.idle,
                    label,
                )
                .await?;
                Ok(Events::Http(events))
            }
            Credentials::ChatGpt(auth) => {
                let credential = auth
                    .credential()
                    .await
                    .map_err(|error| error.to_provider_error())?;
                let access_token = credential.access_token.as_deref().unwrap_or_default();
                let authorization = format!("Bearer {access_token}");
                // Without a session there is no next request to speed up.
                if let (Some(sockets), Some(session)) = (&self.sockets, session) {
                    let mut frame = request.body.clone();
                    if let Some(frame) = frame.as_object_mut() {
                        frame.remove("stream");
                        frame.insert("type".to_owned(), json!("response.create"));
                    }
                    let socket_url = socket_url(&url);
                    let opened = sockets
                        .send(SocketRequest {
                            key: session,
                            url: &socket_url,
                            authorization: &authorization,
                            account: credential.account_key(),
                            user_agent: CHATGPT_USER_AGENT,
                            payload: &frame.to_string(),
                            idle: self.idle,
                        })
                        .await?;
                    if let Opened::Events(events) = opened {
                        return Ok(Events::Socket(events));
                    }
                }
                let headers = self.headers(&authorization, CHATGPT_USER_AGENT, session)?;
                let events = post(
                    &self.http,
                    &url,
                    headers,
                    request.body.to_string(),
                    self.idle,
                    label,
                )
                .await?;
                Ok(Events::Http(events))
            }
        }
    }

    fn stream(
        &self,
        id: &str,
        model: &ModelRef,
        context: &Context,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, StreamEvent>> {
        // Never moves a request to another billing route on its own.
        anyhow::ensure!(
            model.provider == id,
            "model {} belongs to provider {}, not {id}",
            model.id,
            model.provider
        );
        let body = build_body(self.route(), model, context, options)?;
        let prepared = Prepared {
            deadline: if model.reasoning.as_deref() == Some(PERSISTENT) {
                last_deadline(&body["input"])
            } else {
                None
            },
            body,
            session: options.session_id.clone().filter(|s| !s.is_empty()),
        };
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(run(
            self.clone(),
            model.clone(),
            prepared,
            cancel,
            Output {
                sender,
                started: false,
            },
        ));
        Ok(
            futures::stream::unfold(receiver, |mut receiver| async move {
                receiver.recv().await.map(|event| (event, receiver))
            })
            .boxed(),
        )
    }
}

/// A header name the caller chose. The credential header is not theirs to set.
fn header_name(name: &str) -> anyhow::Result<HeaderName> {
    let parsed = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| anyhow::anyhow!("invalid header name: {name}"))?;
    anyhow::ensure!(
        parsed != reqwest::header::AUTHORIZATION,
        "the authorization header comes from the key source only"
    );
    Ok(parsed)
}

fn socket_url(url: &str) -> String {
    match url.split_once("://") {
        Some(("https", rest)) => format!("wss://{rest}"),
        Some((_, rest)) => format!("ws://{rest}"),
        None => url.to_owned(),
    }
}

/// The consumer's side of one stream.
struct Output {
    sender: mpsc::UnboundedSender<StreamEvent>,
    started: bool,
}

impl Output {
    fn emit(&mut self, event: StreamEvent) {
        if !self.started {
            self.started = true;
            let _ = self.sender.send(StreamEvent::Start);
        }
        let _ = self.sender.send(event);
    }
}

async fn attempt(
    core: &Core,
    request: &Prepared,
    processor: &mut Processor,
    output: &mut Output,
) -> Result<(), ProviderError> {
    let mut events = core.open(request).await?;
    processor.set_transport(events.name());
    let mut batch = Vec::new();
    while let Some(event) = events.next().await? {
        let flow = processor.handle(&event, &mut batch);
        batch.drain(..).for_each(|event| output.emit(event));
        if flow? == Flow::Done {
            return Ok(());
        }
    }
    Err(processor.interrupted())
}

async fn run(
    core: Core,
    model: ModelRef,
    request: Prepared,
    cancel: CancellationToken,
    mut output: Output,
) {
    let closed = output.sender.clone();
    let mut retries = 0;
    let aborted = || ProviderError::new(ErrorKind::Aborted, "Request was aborted");
    loop {
        let mut processor =
            Processor::new(core.route(), &model).with_prior_deadline(request.deadline.clone());
        let finished = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            // Nobody is listening any more: stop paying for the response.
            _ = closed.closed() => return,
            result = attempt(&core, &request, &mut processor, &mut output) => Some(result),
        };
        let error = match finished {
            None => {
                let message = processor.failed(ad_core::StopReason::Aborted, &aborted());
                return output.emit(StreamEvent::Error { message });
            }
            Some(Ok(())) => {
                return output.emit(StreamEvent::Done {
                    message: processor.completed(),
                });
            }
            Some(Err(error)) => error,
        };
        // Only a refusal that arrived instead of a reply carries a
        // `retry_after`, so nothing shown can be repeated here.
        let delay = error
            .kind
            .is_retryable()
            .then(|| core.retry.delay(retries + 1, error.retry_after))
            .flatten();
        let Some(delay) = delay else {
            let message = processor.failed(ad_core::StopReason::Error, &error);
            return output.emit(StreamEvent::Error { message });
        };
        retries += 1;
        tracing::warn!(retry = retries, ?delay, %error, "retrying the model request");
        output.emit(StreamEvent::Retry {
            delay_ms: delay.as_millis() as u64,
        });
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let message = Processor::new(core.route(), &model).failed(ad_core::StopReason::Aborted, &aborted());
                return output.emit(StreamEvent::Error { message });
            }
            _ = closed.closed() => return,
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

/// OpenAI with an API key, billed per token.
#[derive(Clone)]
pub struct OpenAiProvider {
    core: Core,
}

impl OpenAiProvider {
    pub fn new(keys: Arc<dyn ApiKeySource>) -> anyhow::Result<Self> {
        Ok(OpenAiProvider {
            core: Core::new(Credentials::ApiKey(keys), None)?,
        })
    }

    /// Another server that speaks the Responses API (HTTPS, or this machine).
    pub fn with_base_url(mut self, base_url: &str) -> anyhow::Result<Self> {
        let base_url = base_url.trim_end_matches('/');
        anyhow::ensure!(
            base_url.starts_with("https://") || is_loopback_http(base_url),
            "an API key is only sent over HTTPS"
        );
        self.core.base_url = base_url.to_owned();
        Ok(self)
    }

    /// A header sent with every request, for a server that asks for one. The
    /// credential comes from the key source only.
    pub fn with_header(mut self, name: &str, value: &str) -> anyhow::Result<Self> {
        let name = header_name(name)?;
        // The value may be private, so the error does not quote it.
        let mut value = HeaderValue::from_str(value)
            .map_err(|_| anyhow::anyhow!("invalid value for header {name}"))?;
        value.set_sensitive(true);
        self.core.extra_headers.insert(name, value);
        Ok(self)
    }

    /// The headers that carry the session id (cut like the prompt cache key), in
    /// place of `session_id` and `x-client-request-id`: for a server that
    /// routes a conversation by a header of its own.
    pub fn with_session_headers(mut self, names: &[&str]) -> anyhow::Result<Self> {
        self.core.session_headers = names
            .iter()
            .map(|name| header_name(name))
            .collect::<anyhow::Result<_>>()?;
        Ok(self)
    }

    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.core.retry = retry;
        self
    }

    pub fn with_idle_timeout(mut self, idle: Duration) -> Self {
        self.core.idle = idle;
        self
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
    fn id(&self) -> &str {
        API_KEY_PROVIDER_ID
    }

    async fn stream(
        &self,
        model: &ModelRef,
        context: &Context,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, StreamEvent>> {
        self.core
            .stream(API_KEY_PROVIDER_ID, model, context, options, cancel)
    }
}

/// The ChatGPT subscription. Keep one instance: it owns the WebSocket
/// connections that hold each session's prompt cache.
#[derive(Clone)]
pub struct CodexProvider {
    core: Core,
    timings: SocketTimings,
}

impl CodexProvider {
    pub fn new(auth: ChatGptAuth) -> anyhow::Result<Self> {
        let timings = SocketTimings::default();
        let sockets = (Transport::from_env() == Transport::Auto).then(|| SocketPool::new(timings));
        Ok(CodexProvider {
            core: Core::new(Credentials::ChatGpt(auth), sockets)?,
            timings,
        })
    }

    /// A fake server on this machine. The ChatGPT token goes nowhere else but
    /// the official address.
    pub fn with_loopback_base_url(mut self, base_url: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            is_loopback_http(base_url),
            "refusing to send the ChatGPT credential outside the official Responses endpoint"
        );
        self.core.base_url = base_url.trim_end_matches('/').to_owned();
        Ok(self)
    }

    pub fn with_transport(mut self, transport: Transport) -> Self {
        self.core.sockets = (transport == Transport::Auto).then(|| SocketPool::new(self.timings));
        self
    }

    pub fn with_socket_timings(mut self, timings: SocketTimings) -> Self {
        self.timings = timings;
        if self.core.sockets.is_some() {
            self.core.sockets = Some(SocketPool::new(timings));
        }
        self
    }

    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.core.retry = retry;
        self
    }

    pub fn with_idle_timeout(mut self, idle: Duration) -> Self {
        self.core.idle = idle;
        self
    }

    /// Closes the connection kept for a session that is over.
    pub fn close_session(&self, session_id: &str) {
        if let Some(sockets) = &self.core.sockets {
            sockets.close_session(session_id);
        }
    }

    /// Closes every kept connection (sign-out, shutdown).
    pub fn close_connections(&self) {
        if let Some(sockets) = &self.core.sockets {
            sockets.close_all();
        }
    }

    /// One request without a session (so over HTTP) and without retries.
    pub(crate) async fn open_once(&self, body: Value) -> Result<Events, ProviderError> {
        self.core
            .open(&Prepared {
                body,
                session: None,
                deadline: None,
            })
            .await
    }

    pub(crate) fn chatgpt(&self) -> (&reqwest::Client, &str, Option<&ChatGptAuth>) {
        let auth = match &self.core.credentials {
            Credentials::ChatGpt(auth) => Some(auth),
            Credentials::ApiKey(_) => None,
        };
        (&self.core.http, &self.core.base_url, auth)
    }
}

#[async_trait]
impl Provider for CodexProvider {
    fn id(&self) -> &str {
        CHATGPT_PROVIDER_ID
    }

    async fn stream(
        &self,
        model: &ModelRef,
        context: &Context,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, StreamEvent>> {
        self.core
            .stream(CHATGPT_PROVIDER_ID, model, context, options, cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_only_waits_when_told_how_long_and_only_twice() {
        let policy = RetryPolicy::default();
        let seven = Some(Duration::from_secs(7));
        assert_eq!(
            [1, 2, 3].map(|retry| policy.delay(retry, seven)),
            [seven, seven, None]
        );
        assert_eq!(policy.delay(1, None), None);
        assert_eq!(policy.delay(1, Some(Duration::from_secs(61))), None);
        assert_eq!(RetryPolicy::none().delay(1, seven), None);
    }

    #[test]
    fn the_socket_address_follows_the_resource() {
        assert_eq!(
            socket_url(&format!("{OFFICIAL_RESOURCE}/responses")),
            "wss://api.openai.com/v1/responses"
        );
        assert_eq!(
            socket_url("http://127.0.0.1:9/v1/responses"),
            "ws://127.0.0.1:9/v1/responses"
        );
    }

    #[test]
    fn the_token_cannot_be_sent_elsewhere() {
        let store = Arc::new(crate::auth::MemoryCredentialStore::default());
        let provider = CodexProvider::new(ChatGptAuth::new(store).unwrap()).unwrap();
        assert!(
            provider
                .clone()
                .with_loopback_base_url("https://example.com/v1")
                .is_err()
        );
        assert!(
            provider
                .with_loopback_base_url("http://127.0.0.1:9/v1")
                .is_ok()
        );
    }
}
