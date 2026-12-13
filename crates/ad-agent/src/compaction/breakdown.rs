//! 次の要求の文脈を、種類ごとの推定トークン数に分ける (ログ・診断用)。
//!
//! 数え方は `compaction.rs` の見積もり (`estimate_text_tokens` と各 overhead) を
//! そのまま使い、`total` は `estimate_envelope + estimate_all` と必ず一致する。
//! プロバイダーが報告した使用量は見ない: `context_tokens` とは別物で、
//! ここにあるのは全部推定値。本文・ファイル名・ツール名は結果に含めない。

use ad_core::{ContentBlock, Message, ToolSpec};
use serde::Serialize;

use super::{
    BLOCK_OVERHEAD, IMAGE_TOKENS, MESSAGE_OVERHEAD, estimate_text_tokens, is_summary_message,
};

/// ad-ptc の `js` ツール名。ad-agent は ad-ptc に依存しないので、同じ文字列をここに置く。
const PTC_TOOL_NAME: &str = "js";

/// 推定トークン数の内訳。各欄は重ならず、足すと `total` になる。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ContextBreakdown {
    /// 見積もりの合計 (実使用量ではない)。
    pub total: u64,
    pub system_prompt: u64,
    /// ツール定義 (名前・説明・スキーマ)。
    pub tools: u64,
    pub user: u64,
    /// 要約メッセージ (`is_summary_message`) の本文。
    pub summary: u64,
    pub assistant_text: u64,
    pub thinking: u64,
    /// ツール呼び出しの名前と引数。`js` の `code` / `data` 以外の分も含む。
    pub tool_arguments: u64,
    /// `js` 呼び出しの `code` (JSON 文字列としての大きさ)。
    pub ptc_code: u64,
    /// `js` 呼び出しの `data`。
    pub ptc_data: u64,
    /// ツール結果のテキスト。
    pub tool_results: u64,
    pub images: u64,
    /// メッセージとブロックごとの固定の上乗せ、ツール定義の枠。
    pub overhead: u64,
    pub messages: u64,
    pub tool_specs: u64,
    pub tool_calls: u64,
    /// `tool_calls` のうち `js` の件数。
    pub ptc_calls: u64,
    pub image_count: u64,
}

impl ContextBreakdown {
    fn add_call(&mut self, name: &str, arguments: &serde_json::Value) {
        self.tool_calls += 1;
        let name_tokens = estimate_text_tokens(name);
        let all = name_tokens + estimate_text_tokens(&arguments.to_string());
        let (mut code, mut data) = (0, 0);
        if name == PTC_TOOL_NAME
            && let Some(code_value @ serde_json::Value::String(_)) = arguments.get("code")
        {
            self.ptc_calls += 1;
            code = estimate_text_tokens(&code_value.to_string()).min(all);
            data = arguments
                .get("data")
                .filter(|data| !data.is_null())
                .map_or(0, |data| estimate_text_tokens(&data.to_string()))
                .min(all - code);
        }
        // 切り上げの誤差で合計がずれないよう、残りを引き算で求める。
        self.ptc_code += code;
        self.ptc_data += data;
        self.tool_arguments += all - code - data;
    }
}

/// `context_tokens` が使う見積もり (使用量を基準にしない分) の内訳。
pub fn context_breakdown(
    system_prompt: &str,
    tools: &[ToolSpec],
    messages: &[Message],
) -> ContextBreakdown {
    let mut out = ContextBreakdown {
        system_prompt: estimate_text_tokens(system_prompt),
        overhead: MESSAGE_OVERHEAD,
        messages: messages.len() as u64,
        tool_specs: tools.len() as u64,
        ..Default::default()
    };
    for tool in tools {
        out.overhead += BLOCK_OVERHEAD;
        out.tools += estimate_text_tokens(&tool.name)
            + estimate_text_tokens(&tool.description)
            + estimate_text_tokens(&tool.parameters.to_string());
    }
    for message in messages {
        out.overhead += MESSAGE_OVERHEAD;
        let (content, role) = match message {
            Message::User(m) => (&m.content, Role::User),
            Message::Assistant(m) => (&m.content, Role::Assistant),
            Message::ToolResult(m) => (&m.content, Role::ToolResult),
        };
        let summary = is_summary_message(message);
        for block in content {
            out.overhead += BLOCK_OVERHEAD;
            match block {
                ContentBlock::Text { text } => {
                    let tokens = estimate_text_tokens(text);
                    match role {
                        Role::User if summary => out.summary += tokens,
                        Role::User => out.user += tokens,
                        Role::Assistant => out.assistant_text += tokens,
                        Role::ToolResult => out.tool_results += tokens,
                    }
                }
                ContentBlock::Thinking { text, .. } => out.thinking += estimate_text_tokens(text),
                ContentBlock::Image { .. } => {
                    out.images += IMAGE_TOKENS;
                    out.image_count += 1;
                }
                ContentBlock::ToolCall {
                    name, arguments, ..
                } => out.add_call(name, arguments),
            }
        }
    }
    out.total = out.system_prompt
        + out.tools
        + out.user
        + out.summary
        + out.assistant_text
        + out.thinking
        + out.tool_arguments
        + out.ptc_code
        + out.ptc_data
        + out.tool_results
        + out.images
        + out.overhead;
    out
}

#[derive(Clone, Copy)]
enum Role {
    User,
    Assistant,
    ToolResult,
}

#[cfg(test)]
mod tests {
    use super::super::{estimate_all, estimate_envelope, summary_message};
    use super::*;
    use ad_core::{AssistantMessage, StopReason, ToolResultMessage, Usage, UserMessage};
    use serde_json::{Value, json};

    fn user(text: &str) -> Message {
        Message::User(UserMessage {
            content: vec![ContentBlock::text(text)],
            timestamp: 1,
        })
    }

    fn assistant(content: Vec<ContentBlock>) -> Message {
        Message::Assistant(AssistantMessage {
            content,
            provider: "fake".into(),
            model: "m".into(),
            // 報告された使用量は内訳に影響しない。
            usage: Usage {
                input: 99_999,
                ..Default::default()
            },
            stop_reason: StopReason::Stop,
            error: None,
            provider_state: None,
            timestamp: 2,
        })
    }

    fn call(id: &str, name: &str, arguments: Value) -> ContentBlock {
        ContentBlock::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
        }
    }

    fn tool_result(id: &str, content: Vec<ContentBlock>) -> Message {
        Message::ToolResult(ToolResultMessage {
            archive: None,
            tool_call_id: id.into(),
            tool_name: "t".into(),
            content,
            is_error: false,
            timestamp: 3,
        })
    }

    fn spec(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.into(),
            description: "does a thing".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        }
    }

    fn assert_matches_estimate(system: &str, tools: &[ToolSpec], messages: &[Message]) {
        let breakdown = context_breakdown(system, tools, messages);
        assert_eq!(
            breakdown.total,
            estimate_envelope(system, tools) + estimate_all(messages)
        );
    }

    #[test]
    fn ordinary_conversation_is_split_by_kind() {
        let tools = [spec("read")];
        let messages = vec![
            user(&"u".repeat(40)),
            assistant(vec![
                ContentBlock::Thinking {
                    text: "t".repeat(80),
                    signature: None,
                },
                ContentBlock::text("a".repeat(120)),
                call("1", "read", json!({"path": "src/main.rs"})),
            ]),
            tool_result("1", vec![ContentBlock::text("r".repeat(400))]),
        ];
        let b = context_breakdown(&"s".repeat(16), &tools, &messages);
        assert_eq!(b.system_prompt, 4);
        assert_eq!(b.user, 10);
        assert_eq!(b.thinking, 20);
        assert_eq!(b.assistant_text, 30);
        assert_eq!(b.tool_results, 100);
        assert!(b.tools > 0 && b.tool_arguments > 0);
        assert_eq!((b.ptc_code, b.ptc_data, b.summary, b.images), (0, 0, 0, 0));
        assert_eq!((b.messages, b.tool_specs, b.tool_calls), (3, 1, 1));
        // 枠: 封筒 1 + ツール 1 + メッセージ 3 + ブロック 5。
        assert_eq!(b.overhead, 4 + 4 + 3 * 4 + 5 * 4);
        assert_matches_estimate(&"s".repeat(16), &tools, &messages);
    }

    #[test]
    fn ptc_code_and_data_are_not_counted_in_other_arguments() {
        let code = "const x = await sh('ls');\nreturn x;".repeat(10);
        let arguments = json!({"code": code, "data": {"rows": [1, 2, 3]}, "timeout": 30});
        let messages = vec![assistant(vec![call("1", "js", arguments.clone())])];
        let b = context_breakdown("", &[], &messages);
        assert_eq!(b.ptc_calls, 1);
        assert_eq!(b.tool_calls, 1);
        assert!(b.ptc_code > 50);
        assert_eq!(b.ptc_data, estimate_text_tokens(r#"{"rows":[1,2,3]}"#));
        // 残りは名前と枠組み (キー・timeout) だけで、code の分は入らない。
        let whole = estimate_text_tokens("js") + estimate_text_tokens(&arguments.to_string());
        assert_eq!(b.tool_arguments + b.ptc_code + b.ptc_data, whole);
        assert!(b.tool_arguments < b.ptc_code);
        assert_matches_estimate("", &[], &messages);

        // data が無い・null、code が文字列でない場合は通常の引数として数える。
        let plain = vec![
            assistant(vec![call("1", "js", json!({"code": "1+1", "data": null}))]),
            assistant(vec![call("2", "js", json!({"code": 5}))]),
            assistant(vec![call("3", "other", json!({"code": "x"}))]),
        ];
        let b = context_breakdown("", &[], &plain);
        assert_eq!((b.ptc_calls, b.tool_calls, b.ptc_data), (1, 3, 0));
        assert_matches_estimate("", &[], &plain);
    }

    #[test]
    fn images_are_counted_wherever_they_appear() {
        let image = || ContentBlock::Image {
            data: "x".repeat(100_000),
            media_type: "image/png".into(),
        };
        let messages = vec![
            Message::User(UserMessage {
                content: vec![ContentBlock::text("look"), image()],
                timestamp: 1,
            }),
            tool_result("1", vec![image(), ContentBlock::text("ok")]),
        ];
        let b = context_breakdown("", &[], &messages);
        assert_eq!((b.image_count, b.images), (2, 2 * IMAGE_TOKENS));
        assert_eq!((b.user, b.tool_results), (1, 1));
        assert_matches_estimate("", &[], &messages);
    }

    #[test]
    fn summary_is_separate_from_user_text_and_total_ignores_usage() {
        let kept = vec![user("hello"), assistant(vec![ContentBlock::text("hi")])];
        let mut messages = vec![summary_message(&"s".repeat(400), &kept)];
        messages.extend(kept);
        let b = context_breakdown("", &[], &messages);
        assert!(b.summary > 100);
        assert_eq!(b.user, 2);
        assert_eq!(b.assistant_text, 1);
        assert_matches_estimate("", &[], &messages);
        // 応答の使用量 (99,999) は含まれない。
        assert!(b.total < 1_000);
    }

    #[test]
    fn japanese_text_and_serialized_form_carry_numbers_only() {
        let messages = vec![user("日本語の文章")];
        let b = context_breakdown("指示", &[], &messages);
        assert_eq!((b.system_prompt, b.user), (2, 6));
        let json = serde_json::to_string(&b).unwrap();
        assert!(json.contains("\"total\":"));
        assert!(!json.contains("日本語"));
        assert_matches_estimate("指示", &[], &messages);
        assert_eq!(context_breakdown("", &[], &[]).total, MESSAGE_OVERHEAD);
    }
}
