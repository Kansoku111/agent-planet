//! Sending a request and reading its stream: cancellation, retries and the
//! idle timeout.

use std::sync::Arc;
use std::time::Duration;

use ad_core::{
    AssistantMessage, CancellationToken, Context, ModelRef, Provider, StopReason, StreamEvent, StreamOptions, now_ms,
};
use anyhow::{Context as _, bail};
use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::time::{sleep, timeout};

use crate::accumulate::{Accumulator, Ending};
use crate::config::{ApiKey, ChatConfig, Compat, RetryPolicy};
use crate::failure::Failure;
use crate::request::build_body;
use crate::sse::{SseDecoder, SseEvent};

/// A generic client name: nothing about the user or the machine.
const CLIENT_NAME: &str = concat!("agent-desk/", env!("CARGO_PKG_VERSION"));
/// Enough of an error body to explain the failure.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// One OpenAI-compatible endpoint.
#[derive(Debug)]
pub struct ChatProvider {
    config: Arc<ChatConfig>,
    key: ApiKey,
    url: reqwest::Url,
    client: reqwest::Client,
}

impl ChatProvider {
    pub fn new(config: ChatConfig, key: ApiKey) -> anyhow::Result<Self> {
        if config.id.is_empty() {
            bail!("プロバイダー ID がありません");
        }
        let base = crate::local::normalize_base_url(&config.base_url)?;
        let url: reqwest::Url = format!("{base}/chat/completions")
            .parse()
            .context("base URL が不正です")?;
        let client = client_for(&url, Duration::from_millis(config.timeouts.connect_ms))?;
        Ok(ChatProvider {
            config: Arc::new(config),
            key,
            url,
            client,
        })
    }

    pub fn config(&self) -> &ChatConfig {
        &self.config
    }

    fn headers(&self, key: Option<&str>, options: &StreamOptions) -> anyhow::Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        headers.insert(USER_AGENT, HeaderValue::from_static(CLIENT_NAME));
        if let Some(key) = key {
            // The error must not quote the value.
            let mut value = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| anyhow::anyhow!("{} の API キーに使えない文字が含まれています", self.config.name))?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        if let Some(session) = options.session_id.as_deref().filter(|s| !s.is_empty()) {
            let value = HeaderValue::from_str(session).context("session_id をヘッダーに使えません")?;
            for name in &self.config.session_headers {
                headers.insert(header_name(name)?, value.clone());
            }
        }
        for (name, value) in &self.config.headers {
            let value = HeaderValue::from_str(value).with_context(|| format!("ヘッダー {name} の値が不正です"))?;
            headers.insert(header_name(name)?, value);
        }
        Ok(headers)
    }
}

fn header_name(name: &str) -> anyhow::Result<HeaderName> {
    HeaderName::from_bytes(name.as_bytes()).with_context(|| format!("ヘッダー名 {name} が不正です"))
}

/// Redirects are refused (the key and conversation go only to the configured
/// endpoint), and a server on this machine is never reached through a proxy.
pub(crate) fn client_for(url: &reqwest::Url, connect: Duration) -> anyhow::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(connect);
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_start_matches('[')
        .trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()) {
        builder = builder.no_proxy();
    }
    builder.build().context("HTTP クライアントを作れませんでした")
}

#[async_trait]
impl Provider for ChatProvider {
    fn id(&self) -> &str {
        &self.config.id
    }

    async fn stream(
        &self,
        model: &ModelRef,
        context: &Context,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, StreamEvent>> {
        // Sending another provider's model here would change who is billed.
        if model.provider != self.config.id {
            bail!(
                "モデル {} はプロバイダー {} のものです（このプロバイダーは {}）",
                model.id,
                model.provider,
                self.config.id
            );
        }
        let wire_id = if self.config.id == crate::presets::LOCAL_LLM {
            crate::local::split_model(&model.id).1
        } else {
            &model.id
        };
        let compat = self.config.compat_for(wire_id);
        let mut body = build_body(&self.config.id, &compat, model, context, options)?;
        if wire_id != model.id {
            body["model"] = Value::from(wire_id);
        }
        let key = self.key.get();
        if key.is_none() && self.config.api_key_required {
            bail!("{} の API キーが設定されていません", self.config.name);
        }
        let request = Request {
            config: self.config.clone(),
            client: self.client.clone(),
            url: self.url.clone(),
            headers: self.headers(key.as_deref(), options)?,
            body: serde_json::to_vec(&body)?,
            compat,
            key,
            context_window: model.context_window,
        };
        let model_id = model.id.clone();
        let (events, receiver) = unbounded_channel();
        tokio::spawn(async move { request.run(model_id, events, cancel).await });
        Ok(futures::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|event| (event, receiver))
        })
        .boxed())
    }
}

struct Request {
    config: Arc<ChatConfig>,
    client: reqwest::Client,
    url: reqwest::Url,
    headers: HeaderMap,
    body: Vec<u8>,
    compat: Compat,
    key: Option<String>,
    context_window: u64,
}

enum Outcome {
    Complete(Ending),
    Failed(Failure),
    Aborted,
}

impl Request {
    async fn run(self, model: String, events: UnboundedSender<StreamEvent>, cancel: CancellationToken) {
        let _ = events.send(StreamEvent::Start);
        let mut reply = Accumulator::default();
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => Outcome::Aborted,
            // The caller dropped the stream: stop and close the connection.
            _ = events.closed() => return,
            result = self.with_retries(&mut reply, &events) => match result {
                Ok(ending) => Outcome::Complete(ending),
                Err(failure) => Outcome::Failed(failure),
            },
        };
        let (stop_reason, error) = match &outcome {
            Outcome::Complete(Ending::Stop) => (StopReason::Stop, None),
            Outcome::Complete(Ending::Length) => (StopReason::Length, None),
            Outcome::Complete(Ending::ToolUse) => (StopReason::ToolUse, None),
            Outcome::Failed(failure) => (
                StopReason::Error,
                Some(failure.render(&self.config.name, self.key.as_deref())),
            ),
            Outcome::Aborted => (StopReason::Aborted, None),
        };
        reply.parse_arguments();
        let provider_state = reply.provider_state(&model);
        let message = AssistantMessage {
            content: std::mem::take(&mut reply.content),
            provider: self.config.id.clone(),
            model,
            usage: reply.usage.clone(),
            stop_reason,
            error,
            provider_state,
            timestamp: now_ms(),
        };
        let _ = events.send(match outcome {
            Outcome::Complete(_) => StreamEvent::Done { message },
            _ => StreamEvent::Error { message },
        });
    }

    async fn with_retries(
        &self,
        reply: &mut Accumulator,
        events: &UnboundedSender<StreamEvent>,
    ) -> Result<Ending, Failure> {
        let policy = &self.config.retry;
        let mut retries = 0;
        loop {
            *reply = Accumulator::default();
            let mut failure = match self.attempt(reply, events).await {
                Ok(ending) => return Ok(ending),
                Err(failure) => failure,
            };
            let allowed = !policy.require_retry_after || failure.retry_after.is_some();
            if !failure.retryable || !allowed || reply.has_output() || retries >= policy.max_retries {
                return Err(failure);
            }
            let delay = match failure.retry_after {
                Some(asked) if asked.as_millis() > u128::from(policy.max_server_delay_ms) => {
                    failure.message.push_str(&format!(
                        " (the server asked to wait {}ms before retrying)",
                        asked.as_millis()
                    ));
                    return Err(failure);
                }
                Some(asked) => asked,
                None => backoff(policy, retries),
            };
            retries += 1;
            // 出力のない失敗を捨てて送り直す。外のループが時間を再試行に数えられるよう伝える。
            let _ = events.send(StreamEvent::Retry {
                delay_ms: delay.as_millis() as u64,
            });
            sleep(delay).await;
        }
    }

    /// One request. Everything that changes `reply` happens between awaits, so
    /// dropping this future on cancel leaves a consistent partial reply.
    async fn attempt(&self, reply: &mut Accumulator, events: &UnboundedSender<StreamEvent>) -> Result<Ending, Failure> {
        let idle = Duration::from_millis(self.config.timeouts.idle_ms);
        let grace = idle.min(Duration::from_millis(self.config.timeouts.finish_grace_ms));
        // The unit is glued on: a bare "450" reads as an HTTP status to text classifiers.
        let idle_failure = || {
            Failure::transient(format!(
                "idle timeout: no data from the server for {}ms",
                idle.as_millis()
            ))
        };
        let send = self
            .client
            .post(self.url.clone())
            .headers(self.headers.clone())
            .body(self.body.clone())
            .send();
        let response = timeout(idle, send)
            .await
            .map_err(|_| idle_failure())?
            .map_err(|error| network_failure("could not reach the server", error))?;
        let status = response.status();
        if !status.is_success() {
            let headers = response.headers().clone();
            let body = read_limited(response, idle).await;
            return Err(Failure::http(status, &headers, &body));
        }
        let is_json = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/json"));
        if is_json {
            // An error with status 200, or a server that ignored `stream: true`.
            let body = read_limited(response, idle).await;
            let value: Value = serde_json::from_str(&body).unwrap_or_default();
            return Err(match value.get("error").filter(|e| !e.is_null()) {
                Some(error) => Failure::in_stream(error),
                None => Failure::fatal("the server did not answer with a stream"),
            });
        }
        let mut stream = response.bytes_stream();
        let mut decoder = SseDecoder::default();
        let mut saw_done = false;
        while !saw_done {
            // After finish_reason only usage and [DONE] can follow.
            let finished = reply.has_finish_reason();
            let (parsed, ended) = match timeout(if finished { grace } else { idle }, stream.next()).await {
                Ok(Some(Ok(bytes))) => (decoder.push(&bytes).map_err(Failure::fatal)?, false),
                Ok(None) => (decoder.finish(), true),
                Ok(Some(Err(_))) | Err(_) if finished => (Vec::new(), true),
                Ok(Some(Err(error))) => return Err(network_failure("connection lost", error)),
                Err(_) => return Err(idle_failure()),
            };
            for event in parsed {
                if event.data.trim() == "[DONE]" {
                    saw_done = true;
                    break;
                }
                apply_event(reply, &event, events, self.config.id == crate::presets::LOCAL_LLM)?;
            }
            if ended {
                break;
            }
        }
        let mut out = Vec::new();
        let ending = reply.complete(
            self.compat.require_finish_reason,
            saw_done,
            self.context_window,
            &mut out,
        )?;
        send_all(events, out);
        Ok(ending)
    }
}

fn apply_event(
    reply: &mut Accumulator,
    event: &SseEvent,
    events: &UnboundedSender<StreamEvent>,
    local: bool,
) -> Result<(), Failure> {
    let is_error = event.event.as_deref() == Some("error");
    // Some proxies send empty `data:` lines as a heartbeat.
    if event.data.trim().is_empty() && !is_error {
        return Ok(());
    }
    let chunk: Value = match serde_json::from_str(&event.data) {
        Ok(chunk) => chunk,
        Err(_) if is_error => return Err(Failure::in_stream(&Value::String(event.data.clone()))),
        // A named event such as `ping` is not part of the reply.
        Err(_) if event.event.as_deref().is_some_and(|name| name != "message") => return Ok(()),
        // Skipping an unreadable chunk would silently drop part of the reply.
        Err(_) => {
            return Err(Failure::transient(
                "stream ended without a readable chunk (invalid JSON)",
            ));
        }
    };
    if is_error {
        let error = chunk.get("error").unwrap_or(&chunk);
        return Err(Failure::in_stream(error));
    }
    let mut out = Vec::new();
    reply.apply(&chunk, &mut out)?;
    // llama.cpp may send this on every delta, Strata on the final chunk only.
    // The usage-only chunk can have empty choices. Ignore pre-output samples on retries.
    if local
        && reply.has_output()
        && let Some(tokens_per_second) = chunk.pointer("/timings/predicted_per_second").and_then(Value::as_f64)
        && tokens_per_second.is_finite()
        && tokens_per_second > 0.0
    {
        out.push(StreamEvent::DecodeSpeed { tokens_per_second });
    }
    send_all(events, out);
    Ok(())
}

fn send_all(events: &UnboundedSender<StreamEvent>, out: Vec<StreamEvent>) {
    for event in out {
        let _ = events.send(event);
    }
}

fn network_failure(what: &str, error: reqwest::Error) -> Failure {
    // The URL is the configured endpoint; the cause chain says what went wrong.
    let error = error.without_url();
    let mut detail = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        detail.push_str(": ");
        detail.push_str(&cause.to_string());
        source = cause.source();
    }
    Failure::transient(format!("network error: {what}: {detail}"))
}

async fn read_limited(response: reqwest::Response, idle: Duration) -> String {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Ok(Some(Ok(bytes))) = timeout(idle, stream.next()).await {
        body.extend_from_slice(&bytes);
        if body.len() >= MAX_ERROR_BODY {
            body.truncate(MAX_ERROR_BODY);
            break;
        }
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// Exponential delay, spread by ±jitter so parallel tasks do not retry together.
fn backoff(policy: &RetryPolicy, retries: u32) -> Duration {
    let base = policy
        .initial_delay_ms
        .saturating_mul(1u64 << retries.min(32))
        .min(policy.max_delay_ms);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let spread = f64::from(nanos % 2001) / 1000.0 - 1.0;
    let delay = base as f64 * (1.0 + policy.jitter.clamp(0.0, 1.0) * spread);
    Duration::from_millis((delay as u64).min(policy.max_delay_ms))
}
