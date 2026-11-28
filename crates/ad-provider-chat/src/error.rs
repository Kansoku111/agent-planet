//! Reading provider failures. ad-core carries a failure only as text in
//! `AssistantMessage::error`, so the classification works on that text and the
//! messages this crate writes are shaped for it: HTTP failures contain
//! `HTTP <status>`, and context overflows start with
//! [`CONTEXT_OVERFLOW_MARKER`].
//!
//! The wording lists come from pi-ai (MIT, `utils/overflow.js` and
//! `utils/retry.js`) and from the classifier of the previous app's runtime.

use std::sync::LazyLock;

use ad_core::{AssistantMessage, StopReason};
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Prefix of an error message that means "the request does not fit the model's
/// context window": compacting the conversation helps, retrying does not.
pub const CONTEXT_OVERFLOW_MARKER: &str = "context_length_exceeded";

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    ContextOverflow,
    /// Balance or plan limit used up; waiting a few seconds does not help.
    Quota,
    RateLimit,
    Auth,
    InvalidRequest,
    Server,
    Timeout,
    Network,
    Other,
}

impl ErrorKind {
    /// Whether the same request may succeed when sent again.
    pub fn is_transient(self) -> bool {
        matches!(
            self,
            ErrorKind::RateLimit | ErrorKind::Server | ErrorKind::Timeout | ErrorKind::Network
        )
    }
}

fn pattern(parts: &[&str]) -> Regex {
    Regex::new(&format!("(?i)(?:{})", parts.join("|"))).expect("built-in pattern")
}

static OVERFLOW: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&[
        r"prompt (?:is )?too long",
        r"request_too_large",
        r"input is too long for requested model",
        r"exceeds the context window",
        r"exceeds (?:the )?(?:model'?s )?maximum context length(?: of [\d,]+ tokens?|\s*\([\d,]+\))",
        r"input token count.*exceeds the maximum",
        r"maximum prompt length is \d+",
        r"reduce the length of the messages",
        r"maximum context length is \d+ tokens",
        r"exceeds (?:the )?maximum allowed input length of [\d,]+ tokens?",
        r"input \(\d+ tokens\) is longer than the model'?s context length \(\d+ tokens\)",
        r"exceeds the limit of \d+",
        // llama.cpp, including its error type name
        r"exceeds the available context size",
        r"exceed_context_size",
        // LM Studio
        r"greater than the context length",
        r"context window exceeds limit",
        r"exceeded model token limit",
        r"too large for model with \d+ maximum context length",
        r"prompt has [\d,]+ tokens?, but the configured context size is [\d,]+ tokens?",
        r"model_context_window_exceeded",
        r"prompt too long; exceeded (?:max )?context length",
        r"range of input length should be",
        r"context[_ ]length[_ ]exceeded",
        r"context[\s_-](?:length|window)[\s_-](?:exceed(?:ed|s)?|overflow(?:ed)?)",
        r"too many tokens",
        r"token limit exceeded",
    ])
});

/// Throttling text that would otherwise match the broad overflow wording.
static NOT_OVERFLOW: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&[
        r"rate.?limit",
        r"too many requests",
        r"tokens per (?:minute|day)",
        r"\bHTTP 429\b",
    ])
});

static QUOTA: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&[
        // OpenCode's subscription limits arrive as 429s with these names.
        r"GoUsageLimitError",
        r"FreeUsageLimitError",
        r"monthly usage limit reached",
        r"available balance",
        r"insufficient[\s_-]+(?:quota|balance|credits?)",
        r"(?:quota|usage[\s_-]+limit)[\s_-]+(?:exceeded|exhausted|reached)",
        r"exceed(?:ed|s)?[\s_-]+(?:(?:your|the)[\s_-]+)?(?:current[\s_-]+)?quota",
        r"(?:balance|credits?)[\s_-]+(?:exhausted|depleted)",
        r"out[\s_-]+of[\s_-]+(?:credits?|budget)",
        r"\bbilling\b",
        r"\bHTTP 402\b",
    ])
});

static HTTP_STATUS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bHTTP (\d{3})\b").expect("built-in pattern"));

static RATE_LIMIT: LazyLock<Regex> = LazyLock::new(|| pattern(&[r"rate.?limit", r"too many requests"]));

static TIMEOUT: LazyLock<Regex> = LazyLock::new(|| pattern(&[r"timed? ?out", r"timeout"]));

static NETWORK: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&[
        r"network.?error",
        r"connection.?(?:error|refused|lost|reset|closed)",
        r"error sending request",
        r"stream ended (?:before|without)",
        r"other side closed",
        r"socket hang up",
        r"reset before headers",
        r"upstream.?connect",
        r"\bterminated\b",
        r"getaddrinfo|ENOTFOUND|EAI_AGAIN|ECONN[A-Z]+",
    ])
});

static SERVER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(&[
        r"overloaded",
        r"high demand",
        r"service.?unavailable",
        r"server.?error",
        r"internal.?error",
        r"insufficient_system_resource",
        r"provider.?returned.?error",
        r"you can retry your request|try your request again|please retry your request",
        r"ResourceExhausted",
        r"empty response",
    ])
});

/// Classifies the text of a provider failure.
pub fn classify_error(message: &str) -> ErrorKind {
    if message.starts_with(CONTEXT_OVERFLOW_MARKER) {
        return ErrorKind::ContextOverflow;
    }
    if OVERFLOW.is_match(message) && !NOT_OVERFLOW.is_match(message) {
        return ErrorKind::ContextOverflow;
    }
    if QUOTA.is_match(message) {
        return ErrorKind::Quota;
    }
    if let Some(status) = HTTP_STATUS.captures(message).and_then(|c| c[1].parse::<u16>().ok()) {
        return match status {
            401 | 403 => ErrorKind::Auth,
            408 => ErrorKind::Timeout,
            409 | 429 => ErrorKind::RateLimit,
            500.. => ErrorKind::Server,
            400..=499 => ErrorKind::InvalidRequest,
            // A 2xx reply whose body reports a failure: judge it by its words.
            _ => classify_words(message),
        };
    }
    classify_words(message)
}

fn classify_words(message: &str) -> ErrorKind {
    if RATE_LIMIT.is_match(message) {
        ErrorKind::RateLimit
    } else if TIMEOUT.is_match(message) {
        ErrorKind::Timeout
    } else if NETWORK.is_match(message) {
        ErrorKind::Network
    } else if SERVER.is_match(message) {
        ErrorKind::Server
    } else {
        ErrorKind::Other
    }
}

/// Whether a failed reply means the conversation no longer fits the model.
pub fn is_context_overflow(message: &AssistantMessage) -> bool {
    kind_of(message) == Some(ErrorKind::ContextOverflow)
}

/// Whether running the same turn again may succeed. For failures that arrive
/// after output has streamed, which the provider does not retry itself.
pub fn is_retryable(message: &AssistantMessage) -> bool {
    kind_of(message).is_some_and(ErrorKind::is_transient)
}

/// The kind of a failed reply; `None` for a reply that did not fail.
pub fn kind_of(message: &AssistantMessage) -> Option<ErrorKind> {
    if message.stop_reason != StopReason::Error {
        return None;
    }
    Some(classify_error(message.error.as_deref().unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_overflow_wording_of_each_server() {
        for text in [
            "DeepSeek: HTTP 400: This model's maximum context length is 65536 tokens. However, you requested 70000 tokens",
            "HTTP 400: the request exceeds the available context size, try increasing it (type=exceed_context_size_error)",
            "HTTP 400: Trying to keep the first 9000 tokens when context the overflows. The number of tokens to keep from the initial prompt is greater than the context length",
            "HTTP 400: Input length (265330) exceeds model's maximum context length (262144).",
            "HTTP 400: bad request (code=context_length_exceeded)",
            "HTTP 413: Request exceeds the maximum size (type=request_too_large)",
            "HTTP 500: prompt too long; exceeded max context length by 12 tokens",
        ] {
            assert_eq!(classify_error(text), ErrorKind::ContextOverflow, "{text}");
        }
    }

    #[test]
    fn throttling_is_not_overflow() {
        assert_eq!(
            classify_error("HTTP 429: Too many tokens, please wait"),
            ErrorKind::RateLimit
        );
        assert_eq!(
            classify_error("HTTP 400: rate limit: too many tokens per minute"),
            ErrorKind::InvalidRequest
        );
        assert_eq!(
            classify_error("Too many requests: too many tokens"),
            ErrorKind::RateLimit
        );
    }

    #[test]
    fn separates_quota_from_rate_limits() {
        assert_eq!(classify_error("HTTP 402: Insufficient Balance"), ErrorKind::Quota);
        assert_eq!(
            classify_error("HTTP 429: limit (type=GoUsageLimitError)"),
            ErrorKind::Quota
        );
        assert_eq!(
            classify_error("HTTP 429: You exceeded your current quota"),
            ErrorKind::Quota
        );
        assert_eq!(classify_error("HTTP 429: slow down"), ErrorKind::RateLimit);
    }

    #[test]
    fn judges_status_before_words() {
        assert_eq!(classify_error("HTTP 401: invalid key"), ErrorKind::Auth);
        assert_eq!(
            classify_error("HTTP 400: connection error in your tool schema"),
            ErrorKind::InvalidRequest
        );
        assert_eq!(classify_error("HTTP 503: busy"), ErrorKind::Server);
        assert_eq!(
            classify_error("idle timeout: no data from the server for 450ms"),
            ErrorKind::Timeout
        );
        assert_eq!(classify_error("stream ended without finish_reason"), ErrorKind::Network);
        assert_eq!(
            classify_error("server error: finish_reason: insufficient_system_resource"),
            ErrorKind::Server
        );
        assert_eq!(
            classify_error("the model returned an empty response"),
            ErrorKind::Server
        );
        assert_eq!(classify_error("finish_reason: content_filter"), ErrorKind::Other);
    }
}
