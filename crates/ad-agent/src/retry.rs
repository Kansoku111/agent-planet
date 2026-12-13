//! プロバイダーのエラーの分類と、再試行の待ち時間。
//!
//! 文字列パターンは pi の `packages/ai/src/utils/overflow.ts` と `retry.ts`
//! (MIT, Earendil Inc.) の移植で、判定の順序は旧 Agent Desk の
//! `server/retry-patch.js` に合わせている。再試行は同じプロバイダー・同じ
//! モデルに対してだけ行い、別の経路へは切り替えない。

use std::sync::LazyLock;
use std::time::Duration;

use ad_core::{AssistantMessage, StopReason};
use regex::Regex;

use crate::argument_guard::{ARGUMENT_REPEAT_ERROR, ARGUMENT_RUNAWAY_ERROR};

/// このクレートが作るエラー文の目印。分類が文面の偶然の一致に左右されないようにする。
pub const IDLE_TIMEOUT_ERROR: &str = "AGENT_STREAM_IDLE_TIMEOUT";
pub const TRUNCATED_STREAM_ERROR: &str = "AGENT_STREAM_TRUNCATED";
pub const EMPTY_RESPONSE_ERROR: &str = "AGENT_EMPTY_RESPONSE";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// 入力が文脈の上限を超えた。要約してから送り直す。
    ContextOverflow,
    /// 時間を置けば通る見込みがある。
    Transient,
    /// 送り直しても通らない。
    Permanent,
}

/// 旧版の dsh の既定値 (最大 5 回、500 ms から 10 s、ゆらぎ 10%)。
/// 旧版の ChatGPT 経路は 8 回・1 s・30 s・20% を使っていた。
#[derive(Clone, Debug)]
pub struct RetryPolicy {
    /// 最初の要求を除く再試行の回数。0 で再試行しない。
    pub max_retries: u32,
    pub initial_delay: Duration,
    pub max_delay: Duration,
    /// 待ち時間に掛ける ±の割合。
    pub jitter: f64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_retries: 5,
            initial_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(10),
            jitter: 0.1,
        }
    }
}

impl RetryPolicy {
    pub fn disabled() -> Self {
        RetryPolicy {
            max_retries: 0,
            ..Default::default()
        }
    }

    /// `attempt` 回目 (1 始まり) の再試行の前に待つ時間。
    pub fn delay(&self, attempt: u32) -> Duration {
        let doubled = self
            .initial_delay
            .saturating_mul(1u32 << attempt.saturating_sub(1).min(20));
        let capped = doubled.min(self.max_delay);
        if self.jitter <= 0.0 {
            return capped;
        }
        // 同時に失敗した要求が同じ瞬間に戻らないためのゆらぎなので、時刻の端数で足りる。
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let unit = f64::from(nanos % 1_000_000) / 1_000_000.0;
        capped.mul_f64((1.0 + self.jitter * (unit * 2.0 - 1.0)).max(0.0))
    }
}

/// 1 応答分。空白の暴走は長い生成を繰り返さないよう、通常の再試行枠のうち
/// 最大 2 回までにする。途中に通信エラーが挟まっても数え直さない。
#[derive(Default)]
pub(crate) struct RetryAttempts {
    total: u32,
    whitespace: u32,
}

pub(crate) struct Retry {
    pub attempt: u32,
    pub max_attempts: u32,
    pub delay: Duration,
}

impl RetryAttempts {
    pub fn next(&mut self, policy: &RetryPolicy, message: &AssistantMessage) -> Option<Retry> {
        const WHITESPACE_RETRIES: u32 = 2;
        if self.total >= policy.max_retries {
            return None;
        }
        let (attempt, max_attempts) = if message
            .error
            .as_deref()
            .is_some_and(|e| e.starts_with(ARGUMENT_RUNAWAY_ERROR))
        {
            if self.whitespace >= WHITESPACE_RETRIES {
                return None;
            }
            let remaining = policy.max_retries - self.total;
            let max = WHITESPACE_RETRIES.min(self.whitespace + remaining);
            self.whitespace += 1;
            (self.whitespace, max)
        } else {
            (self.total + 1, policy.max_retries)
        };
        self.total += 1;
        Some(Retry {
            attempt,
            max_attempts,
            delay: policy.delay(self.total),
        })
    }
}

fn any_of(patterns: &[&str]) -> Regex {
    Regex::new(&format!("(?i){}", patterns.join("|"))).expect("built-in error patterns are valid")
}

static OVERFLOW: LazyLock<Regex> = LazyLock::new(|| {
    any_of(&[
        r"prompt (?:is )?too long",
        r"prompt exceeds max length",
        r"(?:^|[^a-z0-9_])request_too_large(?:[^a-z0-9_]|$)",
        r"input is too long for requested model",
        r"exceeds the context window",
        r"exceeds (?:the )?(?:model'?s )?maximum context length(?: of [\d,]+ tokens?|\s*\([\d,]+\))",
        r"context window exceeded",
        r"input token count.*exceeds the maximum",
        r"maximum prompt length is \d+",
        r"reduce the length of the messages",
        r"maximum context length is \d+ tokens",
        r"exceeds (?:the )?maximum allowed input length of [\d,]+ tokens?",
        r"input \(\d+ tokens\) is longer than the model'?s context length \(\d+ tokens\)",
        r"exceeds the limit of \d+",
        r"exceeds the available context size",
        r"greater than the context length",
        r"context window exceeds limit",
        r"exceeded model token limit",
        r"too large for model with \d+ maximum context length",
        r"prompt has [\d,]+ tokens?, but the configured context size is [\d,]+ tokens?",
        r"model_context_window_exceeded",
        r"prompt too long; exceeded (?:max )?context length",
        r"range of input length should be",
        r"context[_ ]length[_ ]exceeded",
        r"too many tokens",
        r"token limit exceeded",
        r"^(?:[\w -]+ API error \(413\):|413(?:\s|:|$))",
    ])
});

static NOT_OVERFLOW: LazyLock<Regex> = LazyLock::new(|| {
    any_of(&[
        r"^(?:Throttling error|Service unavailable):",
        r"rate limit",
        r"too many requests",
    ])
});

/// 利用枠や請求の上限。429 で返っても待って通るものではない。
static PERMANENT_LIMIT: LazyLock<Regex> = LazyLock::new(|| {
    any_of(&[
        r"GoUsageLimitError",
        r"FreeUsageLimitError",
        r"Monthly usage limit reached",
        r"available balance",
        r"insufficient_quota",
        r"out of budget",
        r"quota exceeded",
        r"billing",
        r"subscription[_\s]sharing[_\s].{0,40}usage[_\s]limit",
        r#""code"\s*:\s*"?1308(?:[^0-9]|$)"#,
    ])
});

static AUTH_STATUS: LazyLock<Regex> = LazyLock::new(|| any_of(&[r"\b(?:401|403)\b"]));
static RATE_STATUS: LazyLock<Regex> = LazyLock::new(|| any_of(&[r"\b429\b"]));
static CLIENT_STATUS: LazyLock<Regex> = LazyLock::new(|| any_of(&[r"\b4\d\d\b"]));
/// 大きすぎて閉じられた WebSocket は、同じ内容を送り直しても同じになる。
static TOO_BIG: LazyLock<Regex> = LazyLock::new(|| any_of(&[r"\b1009\b", r"message too big"]));

static TRANSIENT: LazyLock<Regex> = LazyLock::new(|| {
    any_of(&[
        r"overloaded",
        r"server_busy",
        r"servers are currently busy",
        r"currently experiencing high demand",
        r"model is at capacity",
        r"admission ceiling",
        r"rate.?limit",
        r"too many requests",
        r"rate increased too quickly",
        r"(?:^|[^a-z0-9])(?:429|500|502|503|504|520|524|525)(?:[^a-z0-9]|$)",
        r"service.?(?:is.?)?(?:temporarily.?)?unavailable",
        r"provider.?(?:is.?)?temporarily.?unavailable",
        r"server.?error",
        r"internal.?error",
        r"provider.?returned.?(?:an.?)?error",
        r#""type"\s*:\s*"api_error""#,
        r"exceeded request buffer limit while retrying upstream",
        r"unable to forward upstream",
        r"upstream.?request.?failed",
        r"upstream_stream_read_error",
        r"stream was interrupted",
        r"http/?2 stream failed",
        r"network.?error",
        r"connection.?error",
        r"connection.?refused",
        r"connection.?lost",
        r"connection.?closed",
        r"other side closed",
        r"fetch failed",
        r"error sending request",
        r"getaddrinfo",
        r"(?:^|[^a-z0-9_])(?:ECONNRESET|ECONNABORTED|ECONNREFUSED|ETIMEDOUT|EPIPE)(?:[^a-z0-9_]|$)",
        r"connection reset",
        r"ENOTFOUND",
        r"EAI_AGAIN",
        r"upstream.?connect",
        r"reset before headers",
        r"socket hang up",
        r"socket connection was closed",
        r"timed? out",
        r"timeout",
        r"terminated",
        r"websocket.?closed",
        r"websocket.?error",
        r"websocket.?connection.?limit.?reached",
        r"ended without",
        r"stream ended before message_stop",
        r"stream ended before a terminal response event",
        r"SIWC stream did not complete \(interrupted\)",
        r"http2 request did not get a response",
        r"provider finish_reason: error",
        r"provider stopped with: error",
        r"returned an empty response",
        r"stopped before completing the response",
        r"stream disconnected before completion",
        r"cut short after the reply had begun",
        r"ended the response before it was complete",
        r"connection to the provider was reset",
        r"reported a failure while generating the response",
        r"pending stream has been canceled",
        r"retry delay",
        r"you can retry your request",
        r"try your request again",
        r"please retry your request",
        r"repeat the request later",
        r"ResourceExhausted",
        r"subscription_sharing_usage_unavailable",
        r"subscription_sharing_user_unavailable",
    ])
});

/// エラー文から扱いを決める。
pub fn classify_error_text(error: &str) -> ErrorKind {
    if [
        ARGUMENT_RUNAWAY_ERROR,
        ARGUMENT_REPEAT_ERROR,
        IDLE_TIMEOUT_ERROR,
        TRUNCATED_STREAM_ERROR,
        EMPTY_RESPONSE_ERROR,
    ]
    .iter()
    .any(|code| error.starts_with(code))
    {
        return ErrorKind::Transient;
    }
    if PERMANENT_LIMIT.is_match(error) {
        return ErrorKind::Permanent;
    }
    if OVERFLOW.is_match(error) && !NOT_OVERFLOW.is_match(error) {
        return ErrorKind::ContextOverflow;
    }
    if AUTH_STATUS.is_match(error) {
        return ErrorKind::Permanent;
    }
    if CLIENT_STATUS.is_match(error) && !RATE_STATUS.is_match(error) {
        return ErrorKind::Permanent;
    }
    if TOO_BIG.is_match(error) {
        return ErrorKind::Permanent;
    }
    if TRANSIENT.is_match(error) {
        ErrorKind::Transient
    } else {
        ErrorKind::Permanent
    }
}

/// 失敗した応答の扱いを決める既定の判定。
pub fn classify_error(message: &AssistantMessage) -> ErrorKind {
    classify_error_text(message.error.as_deref().unwrap_or_default())
}

/// エラーを返さずに入力を詰め、出力の余地がないまま終わる経路がある
/// (pi の判定)。成功した応答が予算を超えただけでは超過とみなさない
/// (旧版の context-overflow フックと同じ)。
pub(crate) fn is_silent_overflow(message: &AssistantMessage, context_window: u64) -> bool {
    context_window > 0
        && message.stop_reason == StopReason::Length
        && message.usage.output == 0
        && (message.usage.input + message.usage.cache_read) as f64 >= context_window as f64 * 0.99
}

/// 文脈が足りず、何も出力できずに `Length` で終わった応答。プロバイダーが理由を
/// `context_length_exceeded:` で始まる `error` に書く。
pub(crate) fn is_empty_overflow(message: &AssistantMessage) -> bool {
    message.stop_reason == StopReason::Length
        && message.usage.output == 0
        && message
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("context_length_exceeded:"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_overflow_transient_and_permanent() {
        use ErrorKind::*;
        let cases = [
            (
                "prompt is too long: 213462 tokens > 200000 maximum",
                ContextOverflow,
            ),
            (
                "Your input exceeds the context window of this model",
                ContextOverflow,
            ),
            ("400 context_length_exceeded", ContextOverflow),
            (
                "413 {\"error\":{\"type\":\"request_too_large\"}}",
                ContextOverflow,
            ),
            (
                "429 rate limit reached, too many tokens per minute",
                Transient,
            ),
            ("WebSocket closed 1000", Transient),
            (
                "exceeded request buffer limit while retrying upstream",
                Transient,
            ),
            ("HTTP 503 service unavailable", Transient),
            ("529 overloaded_error", Transient),
            ("429 insufficient_quota", Permanent),
            ("subscription_sharing_usage_limit_exceeded", Permanent),
            ("401 unauthorized", Permanent),
            (
                "400 invalid request: connection error in your schema",
                Permanent,
            ),
            ("WebSocket closed 1009 message too big", Permanent),
            ("something unknown", Permanent),
            ("AGENT_STREAM_IDLE_TIMEOUT: no data for 600s", Transient),
            ("AGENT_TOOL_ARGUMENT_RUNAWAY: whitespace", Transient),
            ("AGENT_TOOL_ARGUMENT_REPEAT: 3 characters", Transient),
        ];
        for (text, expected) in cases {
            assert_eq!(classify_error_text(text), expected, "{text}");
        }
    }

    #[test]
    fn delay_doubles_up_to_the_cap() {
        let policy = RetryPolicy {
            jitter: 0.0,
            ..Default::default()
        };
        assert_eq!(policy.delay(1), Duration::from_millis(500));
        assert_eq!(policy.delay(2), Duration::from_millis(1000));
        assert_eq!(policy.delay(6), Duration::from_secs(10));
        assert_eq!(policy.delay(u32::MAX), Duration::from_secs(10));
    }
}
