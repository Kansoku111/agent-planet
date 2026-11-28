//! Failure classification.
//!
//! [`ad_core::AssistantMessage::error`] is only a string, so the strings this
//! provider writes keep the HTTP status, Anthropic's error type and the original
//! message, and [`classify_error`] can recover the kind from them. Kinds that
//! the wording alone does not settle start with a fixed marker, chosen so that
//! the text patterns an agent loop uses (pi's, ported in ad-agent) agree.
//! For the same reason, messages written here carry no stray numbers: a column
//! number such as 412 reads like an HTTP status to those patterns.

use std::time::Duration;

use reqwest::header::HeaderMap;
use serde_json::Value;

/// Start of every context overflow error string.
pub const CONTEXT_OVERFLOW_PREFIX: &str = "context_length_exceeded: ";
const QUOTA_PREFIX: &str = "quota exceeded: ";
const SERVER_PREFIX: &str = "server error: ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The conversation does not fit: compact it, retrying as is cannot work.
    ContextOverflow,
    RateLimit,
    /// Billing, credit or spend cap. Waiting does not help.
    Quota,
    Overloaded,
    Server,
    Timeout,
    Network,
    /// The reply stopped before the protocol said it was complete.
    StreamEnded,
    /// The reply arrived but cannot be used (tool arguments that are not JSON).
    MalformedResponse,
    Auth,
    InvalidRequest,
    Refusal,
    Aborted,
    Other,
}

impl ErrorKind {
    /// Whether running the same request again can succeed.
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            ErrorKind::RateLimit
                | ErrorKind::Overloaded
                | ErrorKind::Server
                | ErrorKind::Timeout
                | ErrorKind::Network
                | ErrorKind::StreamEnded
                | ErrorKind::MalformedResponse
        )
    }
}

pub(crate) const ABORTED_MESSAGE: &str = "Request was aborted";
pub(crate) const IDLE_TIMEOUT_MESSAGE: &str = "Anthropic stream idle timeout";
pub(crate) const STREAM_ENDED_MESSAGE: &str = "Anthropic stream ended";
pub(crate) const NETWORK_PREFIX: &str = "network error: ";
pub(crate) const MALFORMED_PREFIX: &str = "malformed response: ";
pub(crate) const REFUSAL_PREFIX: &str = "refusal: ";
/// Ends the messages about damaged replies: running the turn again can help.
pub(crate) const RETRY_HINT: &str = "; please retry your request";

/// The kind of an error string written by this provider.
pub fn classify_error(message: &str) -> ErrorKind {
    if message.starts_with(CONTEXT_OVERFLOW_PREFIX) {
        return ErrorKind::ContextOverflow;
    }
    if message.starts_with(QUOTA_PREFIX) {
        return ErrorKind::Quota;
    }
    if message.starts_with(SERVER_PREFIX) {
        return ErrorKind::Server;
    }
    if message == ABORTED_MESSAGE {
        return ErrorKind::Aborted;
    }
    if message.starts_with(IDLE_TIMEOUT_MESSAGE) {
        return ErrorKind::Timeout;
    }
    if message.starts_with(STREAM_ENDED_MESSAGE) {
        return ErrorKind::StreamEnded;
    }
    if message.starts_with(NETWORK_PREFIX) {
        return ErrorKind::Network;
    }
    if message.starts_with(MALFORMED_PREFIX) {
        return ErrorKind::MalformedResponse;
    }
    if message.starts_with(REFUSAL_PREFIX) {
        return ErrorKind::Refusal;
    }
    // "<status> <type>: <message>" (HTTP) or "<type>: <message>" (stream event).
    let status = message
        .split_whitespace()
        .next()
        .and_then(|word| word.trim_end_matches(':').parse::<u16>().ok());
    let head = message.split(": ").next().unwrap_or_default();
    let error_type = head.split_whitespace().last().unwrap_or_default();
    classify(status, error_type, message, None)
}

pub fn is_context_overflow(message: &str) -> bool {
    classify_error(message) == ErrorKind::ContextOverflow
}

fn is_overflow_text(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "prompt is too long",
        "request_too_large",
        "exceed context limit",
        "exceeds the context window",
        "model_context_window_exceeded",
        "context_length_exceeded",
        "input is too long",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_quota_text(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "credit balance is too low",
        "spend limit",
        "enforced_spend_limit_reached",
        "insufficient_quota",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn classify(status: Option<u16>, error_type: &str, message: &str, error_code: Option<&str>) -> ErrorKind {
    // Checked before the status: a rate limit text may mention "too many tokens".
    if status == Some(429) || error_type == "rate_limit_error" {
        let capped = error_code == Some("enforced_spend_limit_reached") || is_quota_text(message);
        return if capped { ErrorKind::Quota } else { ErrorKind::RateLimit };
    }
    if status == Some(413) || error_type == "request_too_large" || is_overflow_text(message) {
        return ErrorKind::ContextOverflow;
    }
    if is_quota_text(message) || error_type == "billing_error" || status == Some(402) {
        return ErrorKind::Quota;
    }
    match error_type {
        "overloaded_error" => return ErrorKind::Overloaded,
        "api_error" => return ErrorKind::Server,
        "timeout_error" => return ErrorKind::Timeout,
        "authentication_error" | "permission_error" => return ErrorKind::Auth,
        "invalid_request_error" | "not_found_error" => return ErrorKind::InvalidRequest,
        _ => {}
    }
    match status {
        Some(401 | 403) => ErrorKind::Auth,
        Some(408) => ErrorKind::Timeout,
        Some(409) => ErrorKind::Server,
        Some(529) => ErrorKind::Overloaded,
        Some(500..=599) => ErrorKind::Server,
        Some(400..=499) => ErrorKind::InvalidRequest,
        _ => ErrorKind::Other,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ProviderError {
    pub message: String,
    pub kind: ErrorKind,
    /// Starts as `kind.is_retryable()`; `x-should-retry` can override it.
    pub retryable: bool,
    /// Delay the server asked for.
    pub retry_after: Option<Duration>,
}

impl ProviderError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        let mut message = message.into();
        let marker = match kind {
            ErrorKind::ContextOverflow => CONTEXT_OVERFLOW_PREFIX,
            ErrorKind::Quota => QUOTA_PREFIX,
            ErrorKind::Server => SERVER_PREFIX,
            _ => "",
        };
        if !message.starts_with(marker) {
            message.insert_str(0, marker);
        }
        ProviderError {
            message,
            kind,
            retryable: kind.is_retryable(),
            retry_after: None,
        }
    }

    /// A non-2xx response.
    pub fn from_response(status: u16, headers: &HeaderMap, body: &str) -> Self {
        let json: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let error = &json["error"];
        let error_type = error["type"].as_str().unwrap_or_default();
        let error_code = error["details"]["error_code"].as_str();
        let detail = match error["message"].as_str() {
            Some(text) => text.to_string(),
            None => truncate(body.trim(), 2000),
        };
        let detail = if detail.is_empty() {
            "(no body)".to_string()
        } else {
            detail
        };
        let mut message = if error_type.is_empty() {
            format!("{status}: {detail}")
        } else {
            format!("{status} {error_type}: {detail}")
        };
        if let Some(code) = error_code.filter(|code| !detail.contains(code)) {
            message.push_str(&format!(" (error_code: {code})"));
        }
        let request_id = json["request_id"].as_str().or_else(|| header(headers, "request-id"));
        if let Some(id) = request_id {
            message.push_str(&format!(" (request_id: {id})"));
        }
        let kind = classify(Some(status), error_type, &detail, error_code);
        let mut failure = ProviderError::new(kind, message);
        // The server's verdict wins, except where waiting can never help.
        if !matches!(kind, ErrorKind::ContextOverflow | ErrorKind::Quota) {
            match header(headers, "x-should-retry") {
                Some("true") => failure.retryable = true,
                Some("false") => failure.retryable = false,
                _ => {}
            }
        }
        failure.retry_after = retry_after(headers);
        failure
    }

    /// An `error` event inside a 200 stream.
    pub fn from_event(data: &Value) -> Self {
        let error = &data["error"];
        let error_type = error["type"].as_str().unwrap_or("error");
        let detail = error["message"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| truncate(&data.to_string(), 2000));
        let kind = classify(None, error_type, &detail, error["details"]["error_code"].as_str());
        ProviderError::new(kind, format!("{error_type}: {detail}"))
    }

    /// The history check rejected a replayed thinking block. Only a request
    /// without those blocks can succeed.
    pub fn is_invalid_thinking_signature(&self) -> bool {
        self.kind == ErrorKind::InvalidRequest && self.message.contains("Invalid `signature` in `thinking` block")
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    if let Some(ms) = header(headers, "retry-after-ms").and_then(|v| v.trim().parse::<f64>().ok()) {
        return Duration::try_from_secs_f64(ms.max(0.0) / 1000.0).ok();
    }
    let value = header(headers, "retry-after")?.trim();
    if let Ok(seconds) = value.parse::<f64>() {
        return Duration::try_from_secs_f64(seconds.max(0.0)).ok();
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let wait = date.timestamp_millis() - ad_core::now_ms();
    Some(Duration::from_millis(wait.max(0) as u64))
}

pub(crate) fn truncate(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    fn response(status: u16, body: &str) -> ProviderError {
        ProviderError::from_response(status, &HeaderMap::new(), body)
    }

    fn body(error_type: &str, message: &str) -> String {
        serde_json::json!({"type": "error", "error": {"type": error_type, "message": message}}).to_string()
    }

    #[test]
    fn classification_survives_the_error_string() {
        let cases = [
            (
                400,
                "invalid_request_error",
                "prompt is too long: 213462 tokens > 200000 maximum",
                ErrorKind::ContextOverflow,
            ),
            (
                400,
                "invalid_request_error",
                "input length and `max_tokens` exceed context limit: 199000 + 8192 > 200000",
                ErrorKind::ContextOverflow,
            ),
            (
                413,
                "request_too_large",
                "Request exceeds the maximum size",
                ErrorKind::ContextOverflow,
            ),
            (
                429,
                "rate_limit_error",
                "Too many tokens per minute: rate limit reached",
                ErrorKind::RateLimit,
            ),
            (
                429,
                "rate_limit_error",
                "You have reached your monthly spend limit",
                ErrorKind::Quota,
            ),
            (
                400,
                "invalid_request_error",
                "Your credit balance is too low to access the API",
                ErrorKind::Quota,
            ),
            (529, "overloaded_error", "Overloaded", ErrorKind::Overloaded),
            (500, "api_error", "Internal server error", ErrorKind::Server),
            (401, "authentication_error", "invalid x-api-key", ErrorKind::Auth),
            (
                400,
                "invalid_request_error",
                "messages: roles must alternate",
                ErrorKind::InvalidRequest,
            ),
            (404, "not_found_error", "model: claude-nope", ErrorKind::InvalidRequest),
        ];
        for (status, error_type, message, kind) in cases {
            let failure = response(status, &body(error_type, message));
            assert_eq!(failure.kind, kind, "{message}");
            assert_eq!(classify_error(&failure.message), kind, "{}", failure.message);
        }
        let bare = response(502, "<html>bad gateway</html>");
        assert_eq!(classify_error(&bare.message), ErrorKind::Server);
        let event = ProviderError::from_event(
            &serde_json::json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
        );
        assert_eq!(classify_error(&event.message), ErrorKind::Overloaded);
        assert!(event.retryable);
    }

    #[test]
    fn retry_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("7"));
        assert_eq!(
            ProviderError::from_response(429, &headers, "").retry_after,
            Some(Duration::from_secs(7))
        );
        headers.insert("retry-after-ms", HeaderValue::from_static("25"));
        assert_eq!(
            ProviderError::from_response(429, &headers, "").retry_after,
            Some(Duration::from_millis(25))
        );

        let mut dated = HeaderMap::new();
        let later = (chrono::Utc::now() + chrono::Duration::seconds(30)).to_rfc2822();
        dated.insert("retry-after", HeaderValue::from_str(&later).unwrap());
        let wait = ProviderError::from_response(503, &dated, "").retry_after.unwrap();
        assert!(
            wait > Duration::from_secs(25) && wait <= Duration::from_secs(31),
            "{wait:?}"
        );

        let mut verdict = HeaderMap::new();
        verdict.insert("x-should-retry", HeaderValue::from_static("false"));
        assert!(!ProviderError::from_response(500, &verdict, "").retryable);
        verdict.insert("x-should-retry", HeaderValue::from_static("true"));
        assert!(ProviderError::from_response(400, &verdict, "").retryable);
    }
}
