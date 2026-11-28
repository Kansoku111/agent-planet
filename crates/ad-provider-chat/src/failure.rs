//! One failed attempt: what to tell the caller and whether to try again.

use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde_json::Value;

use crate::error::{CONTEXT_OVERFLOW_MARKER, ErrorKind, classify_error};

const MAX_DETAIL_CHARS: usize = 2000;

#[derive(Debug)]
pub(crate) struct Failure {
    pub message: String,
    pub retryable: bool,
    /// The wait the server asked for.
    pub retry_after: Option<Duration>,
}

impl Failure {
    pub fn transient(message: impl Into<String>) -> Self {
        Failure {
            message: message.into(),
            retryable: true,
            retry_after: None,
        }
    }

    pub fn fatal(message: impl Into<String>) -> Self {
        Failure {
            message: message.into(),
            retryable: false,
            retry_after: None,
        }
    }

    /// An error object delivered inside a successful response.
    pub fn in_stream(error: &Value) -> Self {
        let detail = describe(error);
        let status = ["status", "status_code", "code"]
            .iter()
            .find_map(|key| error.get(*key).and_then(Value::as_u64))
            .filter(|status| (400..600).contains(status));
        let message = match status {
            Some(status) => format!("HTTP {status}: {detail}"),
            None => format!("stream error: {detail}"),
        };
        let retryable = classify_error(&message).is_transient();
        Failure {
            message,
            retryable,
            retry_after: None,
        }
    }

    /// A non-2xx response.
    pub fn http(status: StatusCode, headers: &HeaderMap, body: &str) -> Self {
        let detail = match serde_json::from_str::<Value>(body) {
            Ok(value) => describe(value.get("error").filter(|e| !e.is_null()).unwrap_or(&value)),
            Err(_) if body.trim().is_empty() => "(no body)".into(),
            Err(_) => truncate(body.trim()),
        };
        let message = if status.is_redirection() {
            // Following it could hand the key and conversation to another host.
            format!(
                "HTTP {}: the server redirected the request, which is not followed. Check the base URL",
                status.as_u16()
            )
        } else {
            format!("HTTP {}: {detail}", status.as_u16())
        };
        let kind = classify_error(&message);
        let code = status.as_u16();
        let by_status = matches!(code, 408 | 409 | 429) || code >= 500;
        let retryable = !matches!(kind, ErrorKind::ContextOverflow | ErrorKind::Quota)
            && match header(headers, "x-should-retry") {
                Some("true") => true,
                Some("false") => false,
                _ => by_status,
            };
        Failure {
            message,
            retryable,
            retry_after: retry_after(headers),
        }
    }

    /// The text stored in `AssistantMessage::error`.
    pub fn render(&self, provider_name: &str, key: Option<&str>) -> String {
        let (overflow, detail) = match self.message.strip_prefix(CONTEXT_OVERFLOW_MARKER) {
            Some(rest) => (true, rest.trim_start_matches([':', ' '])),
            None => (
                classify_error(&self.message) == ErrorKind::ContextOverflow,
                self.message.as_str(),
            ),
        };
        let mut text = if overflow {
            format!("{CONTEXT_OVERFLOW_MARKER}: {provider_name}: {detail}")
        } else {
            format!("{provider_name}: {detail}")
        };
        // Some servers quote the key they rejected; it must not reach history or logs.
        if let Some(key) = key.filter(|key| key.len() >= 6) {
            text = text.replace(key, "***");
        }
        text
    }
}

fn describe(error: &Value) -> String {
    if let Some(text) = error.as_str() {
        return truncate(text);
    }
    let message = ["message", "detail", "error_description"]
        .iter()
        .find_map(|key| error.get(*key).and_then(Value::as_str));
    let Some(message) = message else {
        return truncate(&error.to_string());
    };
    // The type and code often carry the only machine-readable reason
    // (GoUsageLimitError, context_length_exceeded).
    let mut tags = Vec::new();
    for key in ["type", "code"] {
        match error.get(key) {
            Some(Value::String(value)) if !value.is_empty() => tags.push(format!("{key}={value}")),
            Some(Value::Number(value)) => tags.push(format!("{key}={value}")),
            _ => {}
        }
    }
    // OpenRouter-style gateways put the upstream reason here.
    let raw = error.get("metadata").and_then(|m| m.get("raw")).and_then(Value::as_str);
    let mut text = truncate(message);
    if !tags.is_empty() {
        text.push_str(&format!(" ({})", tags.join(", ")));
    }
    if let Some(raw) = raw.filter(|raw| !text.contains(*raw)) {
        text.push(' ');
        text.push_str(&truncate(raw));
    }
    text
}

fn truncate(text: &str) -> String {
    match text.char_indices().nth(MAX_DETAIL_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok()).map(str::trim)
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let millis = |value: f64| (value.is_finite()).then(|| Duration::from_millis(value.clamp(0.0, 1e12) as u64));
    if let Some(value) = header(headers, "retry-after-ms").and_then(|v| v.parse::<f64>().ok()) {
        return millis(value);
    }
    let value = header(headers, "retry-after")?;
    if let Ok(seconds) = value.parse::<f64>() {
        return millis(seconds * 1000.0);
    }
    let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    millis((at.timestamp_millis() - ad_core::now_ms()) as f64)
}
