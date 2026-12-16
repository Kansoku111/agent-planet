//! Anthropic Messages API provider: streaming, API key authentication.
//!
//! See the crate README for the choices behind the request shape.

mod assemble;
mod config;
mod error;
mod models;
mod request;
mod sse;

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ad_core::{
    AssistantMessage, CancellationToken, Context, ModelRef, Provider, StopReason, StreamEvent, StreamOptions,
};
use anyhow::{Context as _, Result, bail};
use async_trait::async_trait;
use futures::StreamExt as _;
use futures::stream::BoxStream;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use tokio::sync::mpsc;

pub use config::{
    AnthropicConfig, CacheRetention, DEFAULT_API_VERSION, DEFAULT_BASE_URL, DEFAULT_IDLE_TIMEOUT, RetryPolicy,
};
pub use error::{CONTEXT_OVERFLOW_PREFIX, ErrorKind, classify_error, is_context_overflow};
pub use models::{ModelCaps, ThinkingStyle, model_caps};
pub use request::REDACTED_SIGNATURE_PREFIX;

use assemble::Assembler;
use error::{ABORTED_MESSAGE, IDLE_TIMEOUT_MESSAGE, MALFORMED_PREFIX, NETWORK_PREFIX, ProviderError};
use request::RequestPlan;
use sse::SseParser;

const BETA_HEADER: &str = "anthropic-beta";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ERROR_BODY: usize = 64 * 1024;

pub struct AnthropicProvider {
    shared: Arc<Shared>,
}

struct Shared {
    config: AnthropicConfig,
    client: reqwest::Client,
    url: reqwest::Url,
    headers: HeaderMap,
    /// `anthropic-beta` values given in the configuration.
    configured_betas: Vec<String>,
}

impl AnthropicProvider {
    pub fn new(config: AnthropicConfig) -> Result<Self> {
        let url = reqwest::Url::parse(&config.messages_url()).context("invalid Anthropic base URL")?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("the Anthropic base URL must use http or https");
        }

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(
            "anthropic-version",
            HeaderValue::from_str(&config.api_version).context("invalid API version")?,
        );
        if !config.api_key.trim().is_empty() {
            // The parse error is dropped on purpose: it could quote the key.
            let Ok(mut key) = HeaderValue::from_str(config.api_key.trim()) else {
                bail!("the API key contains characters that cannot be sent");
            };
            key.set_sensitive(true);
            headers.insert("x-api-key", key);
        }
        if let Some(workspace) = config.workspace_id.as_deref().filter(|id| !id.is_empty()) {
            headers.insert(
                "anthropic-workspace-id",
                HeaderValue::from_str(workspace).context("invalid workspace id")?,
            );
        }
        let mut configured_betas = Vec::new();
        for (name, value) in &config.headers {
            if name.eq_ignore_ascii_case(BETA_HEADER) {
                // Checked here: one bad value would otherwise drop the whole
                // header, including the betas the request body depends on.
                HeaderValue::from_str(value).context("invalid anthropic-beta value")?;
                configured_betas.extend(
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                        .map(str::to_string),
                );
                continue;
            }
            let name =
                HeaderName::from_bytes(name.as_bytes()).with_context(|| format!("invalid header name: {name}"))?;
            let Ok(mut value) = HeaderValue::from_str(value) else {
                bail!("invalid value for header {name}");
            };
            value.set_sensitive(true);
            headers.insert(name, value);
        }

        let mut client = reqwest::Client::builder()
            // A redirect would carry `x-api-key` to whatever host it names.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(concat!("agent-planet/", env!("CARGO_PKG_VERSION")));
        if matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")) {
            client = client.no_proxy();
        }
        let client = client.build().context("could not create the HTTP client")?;

        Ok(AnthropicProvider {
            shared: Arc::new(Shared {
                config,
                client,
                url,
                headers,
                configured_betas,
            }),
        })
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn id(&self) -> &str {
        &self.shared.config.provider_id
    }

    async fn stream(
        &self,
        model: &ModelRef,
        context: &Context,
        options: &StreamOptions,
        cancel: CancellationToken,
    ) -> Result<BoxStream<'static, StreamEvent>> {
        let config = &self.shared.config;
        if model.provider != config.provider_id {
            bail!(
                "model {} belongs to provider {}, not {}",
                model.id,
                model.provider,
                config.provider_id
            );
        }
        if config.api_key.trim().is_empty() {
            bail!("No API key for provider: {}", config.provider_id);
        }
        let plan = request::build(config, model, context, options)?;
        // Unbounded so that a slow reader can never keep the final event from
        // being queued; one reply is bounded by the model's output limit.
        let (events, receiver) = mpsc::unbounded_channel();
        let run = Run {
            shared: self.shared.clone(),
            model: model.clone(),
            cancel,
            events,
        };
        tokio::spawn(run.drive(plan));
        Ok(futures::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|event| (event, receiver))
        })
        .boxed())
    }
}

/// One call of [`Provider::stream`], retries included.
struct Run {
    shared: Arc<Shared>,
    model: ModelRef,
    cancel: CancellationToken,
    events: mpsc::UnboundedSender<StreamEvent>,
}

impl Run {
    async fn drive(self, mut plan: RequestPlan) {
        let policy = self.shared.config.retry;
        let mut retries = 0;
        let mut started = false;
        loop {
            let mut reply = Assembler::new(&self.model, plan.effort.clone());
            let outcome = tokio::select! {
                biased;
                () = self.cancel.cancelled() => None,
                // The stream was dropped; dropping the attempt closes the connection.
                () = self.events.closed() => return,
                result = self.attempt(&plan, &mut reply, &mut started) => Some(result),
            };
            let mut failure = match outcome {
                None => return self.fail(reply.snapshot(StopReason::Aborted, Some(ABORTED_MESSAGE.into()))),
                Some(Ok(message)) => {
                    let _ = self.events.send(StreamEvent::Done { message });
                    return;
                }
                Some(Err(failure)) => failure,
            };
            failure.message = self.redact(failure.message);

            if !reply.has_emitted() {
                // The documented recovery when the history no longer matches the
                // thinking blocks in it. It cannot repeat: a second pass finds
                // nothing to strip.
                if failure.is_invalid_thinking_signature() && request::strip_thinking(&mut plan.body) {
                    tracing::warn!("retrying without earlier thinking blocks: {}", failure.message);
                    let _ = self.events.send(StreamEvent::Retry { delay_ms: 0 });
                    continue;
                }
                let allowed = !policy.require_retry_after || failure.retry_after.is_some();
                if failure.retryable && allowed && retries < policy.max_retries {
                    match retry_delay(&policy, failure.retry_after, retries) {
                        Ok(delay) => {
                            retries += 1;
                            tracing::warn!(
                                attempt = retries,
                                max = policy.max_retries,
                                delay_ms = delay.as_millis() as u64,
                                "retrying: {}",
                                failure.message
                            );
                            let _ = self.events.send(StreamEvent::Retry {
                                delay_ms: delay.as_millis() as u64,
                            });
                            tokio::select! {
                                biased;
                                () = self.cancel.cancelled() => {
                                    return self.fail(reply.snapshot(StopReason::Aborted, Some(ABORTED_MESSAGE.into())));
                                }
                                () = self.events.closed() => return,
                                () = tokio::time::sleep(delay) => continue,
                            }
                        }
                        Err(asked) => failure.message.push_str(&format!(
                            " (the server asked to wait {}s before retrying; the limit is {}s)",
                            asked.as_secs(),
                            policy.max_server_delay.as_secs()
                        )),
                    }
                }
            }
            return self.fail(reply.snapshot(StopReason::Error, Some(failure.message)));
        }
    }

    fn fail(&self, message: AssistantMessage) {
        let _ = self.events.send(StreamEvent::Error { message });
    }

    /// A gateway may echo request headers in its error text.
    fn redact(&self, message: String) -> String {
        let key = self.shared.config.api_key.trim();
        if key.len() >= 8 && message.contains(key) {
            message.replace(key, "[redacted]")
        } else {
            message
        }
    }

    async fn attempt(
        &self,
        plan: &RequestPlan,
        reply: &mut Assembler,
        started: &mut bool,
    ) -> Result<AssistantMessage, ProviderError> {
        let idle = self.shared.config.idle_timeout;
        let mut headers = self.shared.headers.clone();
        let mut betas: Vec<&str> = plan.betas.clone();
        for beta in &self.shared.configured_betas {
            if !betas.contains(&beta.as_str()) {
                betas.push(beta);
            }
        }
        if !betas.is_empty()
            && let Ok(value) = HeaderValue::from_str(&betas.join(","))
        {
            headers.insert(BETA_HEADER, value);
        }
        let request = self
            .shared
            .client
            .post(self.shared.url.clone())
            .headers(headers)
            .body(plan.body.to_string());

        let mut response = within(idle, request.send()).await?.map_err(network_error)?;
        let status = response.status();
        if !status.is_success() {
            let headers = response.headers().clone();
            let body = error_body(response, idle).await;
            return Err(ProviderError::from_response(status.as_u16(), &headers, &body));
        }
        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok());
        if let Some(id) = header("request-id") {
            reply.set_request_id(id);
        }
        if header("content-type").is_some_and(|kind| kind.starts_with("application/json")) {
            let body = error_body(response, idle).await;
            return Err(ProviderError::new(
                error::ErrorKind::MalformedResponse,
                format!(
                    "{MALFORMED_PREFIX}expected an event stream, got JSON: {}",
                    ad_core::clip(&body, 500)
                ),
            ));
        }
        if !*started {
            *started = true;
            let _ = self.events.send(StreamEvent::Start);
        }

        let mut parser = SseParser::default();
        let mut deltas = Vec::new();
        loop {
            let chunk = within(idle, response.chunk()).await?.map_err(network_error)?;
            let (events, body_ended) = match chunk {
                Some(bytes) => (parser.push(&bytes), false),
                None => (parser.finish(), true),
            };
            for event in events {
                let handled = reply.handle(&event, &mut deltas);
                for delta in deltas.drain(..) {
                    let _ = self.events.send(delta);
                }
                handled?;
                if reply.is_complete() {
                    return reply.finish();
                }
            }
            if body_ended {
                return reply.finish();
            }
        }
    }
}

/// Applies the idle timeout to one wait for the server.
async fn within<F: Future>(idle: Duration, future: F) -> Result<F::Output, ProviderError> {
    tokio::time::timeout(idle, future).await.map_err(|_| {
        ProviderError::new(
            error::ErrorKind::Timeout,
            format!("{IDLE_TIMEOUT_MESSAGE} after {}ms", idle.as_millis()),
        )
    })
}

fn network_error(error: reqwest::Error) -> ProviderError {
    let error = error.without_url();
    let mut message = format!("{NETWORK_PREFIX}{error}");
    // reqwest's own message is generic; the cause is further down.
    let mut cause = std::error::Error::source(&error);
    while let Some(source) = cause {
        message.push_str(&format!(": {source}"));
        cause = source.source();
    }
    ProviderError::new(error::ErrorKind::Network, message)
}

/// As much of an error body as can be read; the status matters more than it.
async fn error_body(mut response: reqwest::Response, idle: Duration) -> String {
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY {
        match tokio::time::timeout(idle, response.chunk()).await {
            Ok(Ok(Some(chunk))) => body.extend_from_slice(&chunk),
            _ => break,
        }
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// `Err` carries a server requested delay that is too long to wait out.
fn retry_delay(policy: &RetryPolicy, server: Option<Duration>, retries: u32) -> Result<Duration, Duration> {
    if let Some(asked) = server {
        return if asked > policy.max_server_delay {
            Err(asked)
        } else {
            Ok(asked)
        };
    }
    let backoff = policy
        .initial_delay
        .saturating_mul(1_u32 << retries.min(20))
        .min(policy.max_delay);
    // Up to a quarter shorter, so that parallel tasks do not retry in step.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    Ok(backoff.mul_f64(1.0 - 0.25 * f64::from(nanos % 1000) / 1000.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_to_the_cap_and_honours_the_server() {
        let policy = RetryPolicy::default();
        for (retries, full_ms) in [(0, 500), (1, 1000), (2, 2000), (5, 10_000), (63, 10_000)] {
            let delay = retry_delay(&policy, None, retries).unwrap();
            let full = Duration::from_millis(full_ms);
            assert!(delay <= full && delay >= full.mul_f64(0.75), "{retries}: {delay:?}");
        }
        let asked = Duration::from_secs(30);
        assert_eq!(retry_delay(&policy, Some(asked), 0), Ok(asked));
        let too_long = Duration::from_secs(61);
        assert_eq!(retry_delay(&policy, Some(too_long), 0), Err(too_long));
    }

    #[test]
    fn urls_and_first_party() {
        let mut config = AnthropicConfig::new("k");
        assert_eq!(config.messages_url(), "https://api.anthropic.com/v1/messages");
        assert!(config.is_first_party());
        config.base_url = "https://gateway.example/v1/".into();
        assert_eq!(config.messages_url(), "https://gateway.example/v1/messages");
        assert!(!config.is_first_party());
        config.base_url = "https://api.anthropic.com.evil.example".into();
        assert!(!config.is_first_party());
    }

    #[test]
    fn debug_output_hides_secrets() {
        let mut config = AnthropicConfig::new("sk-secret-value");
        config
            .headers
            .push(("authorization".into(), "Bearer other-secret".into()));
        let text = format!("{config:?}");
        assert!(!text.contains("secret"), "{text}");
    }
}
