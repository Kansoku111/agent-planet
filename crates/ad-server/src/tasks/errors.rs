//! A failed turn's message in Japanese, with the raw text as detail (the old describeError,
//! server/thread-utils.js).

use super::model::TurnError;

const MAX_MESSAGE_CHARS: usize = 200;
const MAX_DETAIL_CHARS: usize = 4_000;

pub fn describe(raw: &str, provider: &str) -> TurnError {
    let lower = raw.to_lowercase();
    let has = |needle: &str| lower.contains(needle);
    let chatgpt = provider == "openai-codex";
    let message = if has("missing_credential") || has("missing credential") || has("no api key") {
        if chatgpt {
            "ChatGPT のサインイン情報が見つかりません。設定から再度サインインしてください。"
        } else {
            "必要な API キーが見つかりません。設定で API キーを登録してください。"
        }
        .to_string()
    } else if has_status(&lower, "401")
        || has("unauthorized")
        || has("unauthorised")
        || has("invalid api key")
        || has("invalid_api_key")
        || has("invalid token")
        || has("authentication")
    {
        if chatgpt {
            "ChatGPT の認証に失敗しました。設定から再度サインインしてください。"
        } else {
            "API キーの認証に失敗しました。設定でキーを確認してください。"
        }
        .to_string()
    } else if has("subscription_sharing_usage_limit_exceeded") {
        // ad-provider-openai already replaces the raw text with its own guidance.
        first_line(raw)
    } else if has_status(&lower, "429")
        || has("rate limit")
        || has("rate_limit")
        || has("usage limit")
        || has("quota")
    {
        "利用上限に達しました。しばらく待つか、別のモデルを選んでください。".to_string()
    } else if has("websocket closed") || has("an error occurred while processing your request") {
        "モデルとの接続が途中で切れ、再試行しても戻りませんでした。「続けて」と送ると、ここまでの作業の続きから再開します。".to_string()
    } else {
        first_line(raw)
    };
    TurnError {
        message,
        detail: Some(raw.chars().take(MAX_DETAIL_CHARS).collect()),
    }
}

/// A status code standing alone (not part of a longer number).
fn has_status(text: &str, code: &str) -> bool {
    text.match_indices(code).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + code.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric())
            && !after.is_some_and(|c| c.is_ascii_alphanumeric())
    })
}

pub fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(MAX_MESSAGE_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_failures_are_explained() {
        let auth = describe("HTTP 401 Unauthorized", "local-llm");
        assert!(auth.message.starts_with("API キーの認証"));
        assert_eq!(auth.detail.as_deref(), Some("HTTP 401 Unauthorized"));
        assert!(
            describe("status 429: slow down", "x")
                .message
                .starts_with("利用上限")
        );
        assert_eq!(
            describe("port 14291 refused\nmore", "x").message,
            "port 14291 refused"
        );
    }
}
