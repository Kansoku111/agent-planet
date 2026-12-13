//! Failure classification.
//!
//! The rules follow what the old app did on top of dsh and pi-ai
//! (`server/retry-patch.js`, `dsh-llm-pi-ai`'s `classifyPiAiError`, pi-ai's
//! `utils/retry.js` and `utils/overflow.js`), so the same failures are retried
//! and the same ones end the turn.

use std::sync::LazyLock;
use std::time::Duration;

use ad_core::{AssistantMessage, StopReason};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The code ChatGPT returns when the plan's or this app's usage limit is hit.
pub const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";
/// Shown instead of the service's text, which does not say which limit was hit.
pub const USAGE_LIMIT_MESSAGE: &str = "ChatGPT またはこのアプリの利用上限に達しました。 [ChatGPT Settings → Usage](https://chatgpt.com/settings/usage)";

/// The `incomplete_details.reason` (and error code) of a persistent-reasoning
/// response that ran out of time.
pub const DEADLINE_EXCEEDED: &str = "reasoning_deadline_exceeded";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// The request does not fit the model's context window. Compact, then retry.
    ContextOverflow,
    /// A usage, billing or quota limit. Retrying soon cannot help.
    Quota,
    RateLimit,
    /// Missing, expired or rejected credentials. The user has to act.
    Auth,
    InvalidRequest,
    /// Persistent reasoning reached its 24-hour deadline before the model
    /// finished. Sending the same request again does not help; a new user
    /// message starts a new window.
    ReasoningDeadline,
    Server,
    Timeout,
    Transport,
    /// A successful response without any content.
    EmptyResponse,
    Aborted,
    Other,
}

impl ErrorKind {
    /// Whether sending the same request again may succeed.
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            ErrorKind::RateLimit
                | ErrorKind::Server
                | ErrorKind::Timeout
                | ErrorKind::Transport
                | ErrorKind::EmptyResponse
        )
    }
}

/// One failed attempt. `Display` is the text stored in `AssistantMessage::error`.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct ProviderError {
    pub kind: ErrorKind,
    /// HTTP status, also when it arrived inside a stream or a WebSocket frame.
    pub status: Option<u16>,
    /// The service's error code, when it sent one.
    pub code: Option<String>,
    pub message: String,
    pub retry_after: Option<Duration>,
}

impl ProviderError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        ProviderError {
            kind,
            status: None,
            code: None,
            message: message.into(),
            retry_after: None,
        }
    }

    /// The response ended with `reasoning_deadline_exceeded`. The wording
    /// avoids what the agent loop reads as a transient failure.
    pub(crate) fn deadline_exceeded() -> Self {
        ProviderError {
            kind: ErrorKind::ReasoningDeadline,
            status: None,
            code: Some(DEADLINE_EXCEEDED.to_owned()),
            message: format!(
                "{DEADLINE_EXCEEDED}: the persistent reasoning deadline passed before the model finished. A new message starts a new deadline."
            ),
            retry_after: None,
        }
    }

    /// A failure described by the service: `prefix`, then status, code and text.
    pub(crate) fn from_service(
        prefix: &str,
        status: Option<u16>,
        code: Option<&str>,
        detail: &str,
    ) -> Self {
        let mut message = String::new();
        if !prefix.is_empty() {
            message.push_str(prefix);
            message.push(' ');
        }
        if let Some(status) = status {
            message.push_str(&format!("{status}: "));
        }
        let detail = if code == Some(USAGE_LIMIT_CODE) {
            USAGE_LIMIT_MESSAGE
        } else {
            detail
        };
        match code {
            Some(code) => message.push_str(&format!("{code}: {detail}")),
            None => message.push_str(detail),
        }
        // The text is shown, logged and saved with the session.
        let message = redact(&message);
        let kind = classify(status, code, &message);
        ProviderError {
            kind,
            status,
            code: code.map(str::to_owned),
            message,
            retry_after: None,
        }
    }

    /// An HTTP error response (also a refused WebSocket request).
    pub(crate) fn from_http(label: &str, status: u16, body: &str) -> Self {
        let parsed: Option<Value> = serde_json::from_str(body).ok();
        let error = parsed
            .as_ref()
            .map(|v| v.get("error").filter(|e| !e.is_null()).unwrap_or(v));
        let text = |key: &str| error.and_then(|e| e.get(key)).and_then(Value::as_str);
        let code = text("code").or_else(|| text("type"));
        let detail = text("message")
            .or_else(|| {
                parsed
                    .as_ref()
                    .and_then(|v| v.get("detail"))
                    .and_then(Value::as_str)
            })
            // The OAuth-style shape: {"error": "invalid_token"}.
            .or_else(|| {
                parsed
                    .as_ref()
                    .and_then(|v| v.get("error"))
                    .and_then(Value::as_str)
            })
            .map(str::to_owned)
            .unwrap_or_else(|| {
                let trimmed = body.trim();
                if trimmed.is_empty() {
                    "no error body".to_owned()
                } else {
                    trimmed.chars().take(2000).collect()
                }
            });
        let mut failure =
            Self::from_service(&format!("{label} HTTP error"), Some(status), code, &detail);
        // The type ("invalid_request_error") says more than a missing code, but
        // it must not hide a quota or overflow wording in the message.
        failure.code = code.map(str::to_owned);
        failure
    }

    /// What the UI and the agent loop need to decide about a failed message.
    pub fn info(&self) -> ErrorInfo {
        ErrorInfo {
            kind: self.kind,
            retryable: self.kind.is_retryable(),
            status: self.status,
            code: self.code.clone(),
            retry_after_ms: self.retry_after.map(|d| d.as_millis() as u64),
        }
    }
}

/// Machine-readable form of a failure, stored in a failed message's
/// `provider_state` under `"error"`. Failed messages are never replayed.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorInfo {
    pub kind: ErrorKind,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

/// Hides anything shaped like a credential: a server or a proxy may echo the
/// request it refused.
fn redact(text: &str) -> String {
    static SECRET: LazyLock<Regex> = LazyLock::new(|| {
        pattern(r"eyJ[\w-]+\.[\w-]+\.[\w-]+|\bbearer\s+[\w.~+/=-]{8,}|\bsk-[\w-]{16,}")
    });
    SECRET.replace_all(text, "[REDACTED]").into_owned()
}

/// What kind of failure a failed assistant message holds: the saved
/// [`ErrorInfo`] when this crate wrote the message, else a reading of its text.
/// `None` for a message that did not fail.
pub fn error_info(message: &AssistantMessage) -> Option<ErrorInfo> {
    if message.stop_reason != StopReason::Error && message.stop_reason != StopReason::Aborted {
        return None;
    }
    let saved = message
        .provider_state
        .as_ref()
        .and_then(|state| ErrorInfo::deserialize(&state["error"]).ok());
    saved.or_else(|| {
        let kind = match message.stop_reason {
            StopReason::Aborted => ErrorKind::Aborted,
            _ => classify_text(message.error.as_deref().unwrap_or_default()),
        };
        Some(ErrorInfo {
            kind,
            retryable: kind.is_retryable(),
            status: None,
            code: None,
            retry_after_ms: None,
        })
    })
}

fn pattern(source: &str) -> Regex {
    Regex::new(&format!("(?i){source}")).expect("static pattern")
}

static OVERFLOW: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"context[\s_-](?:length|window)[\s_-](?:exceed|overflow|limit[\s_-]exceeded)",
        r"|exceeds the context window",
        r"|exceeds (?:the )?(?:model'?s )?maximum context length",
        r"|maximum context length is \d+ tokens",
        r"|\b(?:maximum|max)(?:\s+(?:allowed|supported))?\s+context\s+(?:length|window)\b",
        r"|\b(?:input|prompt|request|messages?)\s+(?:is\s+|are\s+)?too\s+(?:large|long)\s+for\s+(?:(?:this|the)\s+)?(?:(?:model(?:'s)?\s+)?context(?:\s+window)?|model)\b",
        r"|\b(?:input|prompt|request|messages?)\b.{0,40}\b(?:exceed(?:s|ed)?|overflows?|is\s+larger\s+than)\b.{0,40}\b(?:the\s+)?(?:model(?:'s)?\s+)?context\b",
        r"|prompt (?:is )?too long",
        r"|too many tokens",
        r"|token limit exceeded",
    ))
});
/// Throttling text that also talks about tokens is not an overflow.
static NOT_OVERFLOW: LazyLock<Regex> = LazyLock::new(|| pattern(r"rate.?limit|too many requests"));
static QUOTA: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"\binsufficient[\s_-]+(?:quota|balance|credits?)\b",
        r"|\b(?:quota|usage[\s_-]+limit)[\s_-]+(?:exceeded|exhausted|reached)\b",
        r"|\bexceed(?:ed|s)?[\s_-]+(?:(?:your|the)[\s_-]+)?(?:current[\s_-]+)?quota\b",
        r"|\b(?:balance|credits?)[\s_-]+(?:exhausted|depleted)\b",
        r"|\bout[\s_-]+of[\s_-]+(?:credits?|budget)\b",
    ))
});
/// pi-ai's wording for limits that a 429 reports but waiting does not lift.
static PERMANENT_LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        "GoUsageLimitError|FreeUsageLimitError|Monthly usage limit reached|available balance|insufficient_quota|out of budget|quota exceeded|billing",
    )
});
static TRANSIENT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        "overloaded|currently experiencing high demand|too many requests|service.?unavailable|server.?error|internal.?error",
        "|provider.?returned.?error|exceeded request buffer limit while retrying upstream",
        "|network.?error|connection.?error|connection.?refused|connection.?lost|other side closed|fetch failed|getaddrinfo",
        "|ENOTFOUND|EAI_AGAIN|upstream.?connect|reset before headers|socket hang up|socket connection was closed",
        "|terminated|websocket.?closed|websocket.?error|ended without|stream ended before",
        "|http2 request did not get a response|retry delay|you can retry your request|try your request again",
        "|please retry your request|ResourceExhausted",
    ))
});

fn code_kind(code: &str) -> Option<ErrorKind> {
    Some(match code {
        "context_length_exceeded" | "context_window_exceeded" => ErrorKind::ContextOverflow,
        "insufficient_quota" | "billing_hard_limit_reached" | USAGE_LIMIT_CODE => ErrorKind::Quota,
        "rate_limit_exceeded" | "rate_limit_error" => ErrorKind::RateLimit,
        "invalid_api_key" | "invalid_authentication" | "token_expired" => ErrorKind::Auth,
        "server_error" | "internal_error" | "server_is_overloaded" | "overloaded_error" => {
            ErrorKind::Server
        }
        _ => return None,
    })
}

/// Classifies a failure from what is known about it. `status` and `code` are
/// trusted before the wording.
pub fn classify(status: Option<u16>, code: Option<&str>, message: &str) -> ErrorKind {
    if code == Some(USAGE_LIMIT_CODE) || message.contains("subscription_sharing_usage_") {
        return ErrorKind::Quota;
    }
    let overflow = OVERFLOW.is_match(message) && !NOT_OVERFLOW.is_match(message);
    if code.and_then(code_kind) == Some(ErrorKind::ContextOverflow) || overflow {
        return ErrorKind::ContextOverflow;
    }
    if let Some(status) = status {
        match status {
            401 | 403 => return ErrorKind::Auth,
            429 => {
                return if PERMANENT_LIMIT.is_match(message) || QUOTA.is_match(message) {
                    ErrorKind::Quota
                } else {
                    ErrorKind::RateLimit
                };
            }
            // Request timeout: nothing was processed.
            408 => return ErrorKind::Timeout,
            400..=499 => return ErrorKind::InvalidRequest,
            500..=599 => return ErrorKind::Server,
            _ => {}
        }
    }
    if let Some(kind) = code.and_then(code_kind) {
        return kind;
    }
    classify_text(message)
}

static AUTH_STATUS: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b(?:401|403)\b"));
static TOO_MANY: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b429\b|rate.?limit"));
static INVALID: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"invalid.?request|payload too large|request body too large|length limit exceeded")
});
static CLIENT_STATUS: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b4\d\d\b"));
static SERVER_STATUS: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b5\d\d\b"));
static TIMEOUT: LazyLock<Regex> = LazyLock::new(|| pattern(r"\btime(?:d)?\s*out\b|timeout"));
static TOO_BIG: LazyLock<Regex> = LazyLock::new(|| pattern(r"\b1009\b|message too big"));
static TRANSPORT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"stream ended (?:before|without)\b|stream was interrupted|did not complete \(interrupted\)|\b(?:network|connection|socket|fetch)\b|\bECONN[A-Z]+\b|premature close",
    )
});

/// Classifies from the error text alone, for a message that was saved without
/// its [`ErrorInfo`].
pub fn classify_text(message: &str) -> ErrorKind {
    if message.contains(DEADLINE_EXCEEDED) {
        return ErrorKind::ReasoningDeadline;
    }
    if message.contains("subscription_sharing_usage_") {
        return ErrorKind::Quota;
    }
    if OVERFLOW.is_match(message) && !NOT_OVERFLOW.is_match(message) {
        return ErrorKind::ContextOverflow;
    }
    if AUTH_STATUS.is_match(message) {
        return ErrorKind::Auth;
    }
    if QUOTA.is_match(message) || (TOO_MANY.is_match(message) && PERMANENT_LIMIT.is_match(message))
    {
        return ErrorKind::Quota;
    }
    if TOO_MANY.is_match(message) {
        return ErrorKind::RateLimit;
    }
    if CLIENT_STATUS.is_match(message) || INVALID.is_match(message) {
        return ErrorKind::InvalidRequest;
    }
    if SERVER_STATUS.is_match(message) {
        return ErrorKind::Server;
    }
    if TIMEOUT.is_match(message) {
        return ErrorKind::Timeout;
    }
    if message.contains("returned an empty response") {
        return ErrorKind::EmptyResponse;
    }
    if TOO_BIG.is_match(message) {
        return ErrorKind::Other;
    }
    if TRANSPORT.is_match(message) {
        return ErrorKind::Transport;
    }
    if PERMANENT_LIMIT.is_match(message) {
        return ErrorKind::Quota;
    }
    if TRANSIENT.is_match(message) {
        return ErrorKind::Transport;
    }
    ErrorKind::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_http_errors_by_status_and_code() {
        let kind = |status, body: &str| ProviderError::from_http("OpenAI", status, body).kind;
        assert_eq!(
            kind(
                400,
                r#"{"error":{"code":"context_length_exceeded","message":"Your input exceeds the context window of this model."}}"#
            ),
            ErrorKind::ContextOverflow
        );
        assert_eq!(
            kind(
                400,
                r#"{"error":{"type":"invalid_request_error","message":"bad field"}}"#
            ),
            ErrorKind::InvalidRequest
        );
        assert_eq!(kind(401, r#"{"detail":"Unauthorized"}"#), ErrorKind::Auth);
        assert_eq!(kind(403, ""), ErrorKind::Auth);
        assert_eq!(
            kind(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#
            ),
            ErrorKind::RateLimit
        );
        assert_eq!(
            kind(
                429,
                r#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#
            ),
            ErrorKind::Quota
        );
        assert_eq!(kind(500, "oops"), ErrorKind::Server);
        assert_eq!(
            kind(503, r#"{"error":{"message":"overloaded"}}"#),
            ErrorKind::Server
        );
    }

    #[test]
    fn usage_limit_is_terminal_and_explained() {
        let body = format!(r#"{{"error":{{"code":"{USAGE_LIMIT_CODE}","message":"limit"}}}}"#);
        let error = ProviderError::from_http("SIWC", 429, &body);
        assert_eq!(error.kind, ErrorKind::Quota);
        assert!(!error.kind.is_retryable());
        assert!(
            error.message.contains("利用上限に達しました"),
            "{}",
            error.message
        );
    }

    #[test]
    fn classifies_the_failures_the_old_app_retried() {
        for text in [
            "SIWC stream did not complete (interrupted)",
            "OpenAI Responses stream ended before a terminal response event",
            "Codex error: An error occurred. You can retry your request.",
            "exceeded request buffer limit while retrying upstream",
            "WebSocket closed 1000",
            "server_error: The server had an error",
            "SIWC stream timed out: no data for 600 s",
            "SIWC stream was interrupted: a tool call never finished",
            "model \"gpt\" returned an empty response (completed with no content)",
        ] {
            assert!(
                classify_text(text).is_retryable(),
                "{text} -> {:?}",
                classify_text(text)
            );
        }
        for text in [
            "SIWC stream error 400: invalid_value: no",
            "WebSocket closed 1009 message too big",
            "insufficient_quota: out of credit",
            "context_length_exceeded: too long",
            "SIWC stream did not complete (response.incomplete): content_filter",
            "something unknown",
        ] {
            assert!(
                !classify_text(text).is_retryable(),
                "{text} -> {:?}",
                classify_text(text)
            );
        }
    }

    #[test]
    fn echoed_credentials_are_hidden() {
        let body = "proxy refused: Authorization: Bearer abcdefgh12345678 token eyJhbGciOi.eyJzdWIiOi.c2lnbmF0 key sk-proj-abcdefghijklmnop";
        let message = ProviderError::from_http("SIWC", 403, body).message;
        for secret in ["abcdefgh12345678", "eyJhbGciOi", "sk-proj-abcdefghijklmnop"] {
            assert!(!message.contains(secret), "{message}");
        }
        assert!(message.contains("403"));
    }

    #[test]
    fn throttling_about_tokens_is_not_an_overflow() {
        assert_eq!(
            classify_text("429: Rate limit reached: too many tokens per minute"),
            ErrorKind::RateLimit
        );
        assert_eq!(
            classify_text("Your input exceeds the context window of this model"),
            ErrorKind::ContextOverflow
        );
    }
}
