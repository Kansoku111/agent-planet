use std::collections::VecDeque;
use std::time::Duration;

use reqwest::header::HeaderMap;
use serde_json::Value;
use tokio::time::timeout;

use super::idle_error;
use super::sse::SseDecoder;
use crate::error::{ErrorKind, ProviderError};

const MAX_ERROR_BODY: usize = 64 * 1024;

fn network_error(label: &str, error: reqwest::Error) -> ProviderError {
    use std::error::Error as _;
    let error = error.without_url();
    let mut message = format!("{label} network error: {error}");
    // reqwest's own text rarely says what went wrong; its causes do.
    let mut cause = error.source();
    while let Some(source) = cause {
        message.push_str(&format!(": {source}"));
        cause = source.source();
    }
    ProviderError::new(ErrorKind::Transport, message)
}

/// How long the service asked to wait (`retry-after-ms`, `retry-after`).
pub(crate) fn retry_after(header: impl Fn(&str) -> Option<String>) -> Option<Duration> {
    let number = |name| {
        header(name)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n >= 0.0)
    };
    if let Some(ms) = number("retry-after-ms") {
        return Some(Duration::from_millis(ms.min(1e12) as u64));
    }
    if let Some(seconds) = number("retry-after") {
        return Some(Duration::from_secs_f64(seconds.min(1e9)));
    }
    let date = header("retry-after")?;
    let until = chrono::DateTime::parse_from_rfc2822(date.trim())
        .ok()?
        .timestamp_millis();
    Some(Duration::from_millis(
        (until - ad_core::now_ms()).max(0) as u64
    ))
}

pub(crate) struct HttpEvents {
    response: reqwest::Response,
    decoder: SseDecoder,
    ready: VecDeque<String>,
    ended: bool,
    idle: Duration,
    label: &'static str,
}

/// Sends the request; an error status becomes the service's error.
pub(crate) async fn post(
    client: &reqwest::Client,
    url: &str,
    headers: HeaderMap,
    body: String,
    idle: Duration,
    label: &'static str,
) -> Result<HttpEvents, ProviderError> {
    let send = client.post(url).headers(headers).body(body).send();
    let response = timeout(idle, send)
        .await
        .map_err(|_| idle_error(label, idle))?
        .map_err(|error| network_error(label, error))?;
    let status = response.status();
    if !status.is_success() {
        let wait = retry_after(|name| {
            response
                .headers()
                .get(name)?
                .to_str()
                .ok()
                .map(str::to_owned)
        });
        let mut response = response;
        let mut body = Vec::new();
        while body.len() < MAX_ERROR_BODY {
            match timeout(Duration::from_secs(30).min(idle), response.chunk()).await {
                Ok(Ok(Some(chunk))) => body.extend_from_slice(&chunk),
                _ => break,
            }
        }
        let mut error =
            ProviderError::from_http(label, status.as_u16(), &String::from_utf8_lossy(&body));
        error.retry_after = wait;
        return Err(error);
    }
    Ok(HttpEvents {
        response,
        decoder: SseDecoder::default(),
        ready: VecDeque::new(),
        ended: false,
        idle,
        label,
    })
}

impl HttpEvents {
    pub async fn next(&mut self) -> Result<Option<Value>, ProviderError> {
        loop {
            while let Some(data) = self.ready.pop_front() {
                // Keep-alives and "[DONE]" are not JSON.
                if let Ok(event) = serde_json::from_str(&data) {
                    return Ok(Some(event));
                }
            }
            if self.ended {
                return Ok(None);
            }
            let chunk = timeout(self.idle, self.response.chunk())
                .await
                .map_err(|_| idle_error(self.label, self.idle))?
                .map_err(|error| network_error(self.label, error))?;
            match chunk {
                Some(chunk) => {
                    let events = self.decoder.feed(&chunk).ok_or_else(|| {
                        ProviderError::new(
                            ErrorKind::Other,
                            format!("{} sent an oversized event", self.label),
                        )
                    })?;
                    self.ready.extend(events);
                }
                None => {
                    self.ended = true;
                    self.ready.extend(self.decoder.finish());
                }
            }
        }
    }
}
