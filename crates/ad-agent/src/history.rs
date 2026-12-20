//! 履歴の扱い: モデルへ送る前の整形と、ストリーム途中の応答の組み立て。

use std::collections::BTreeMap;

use ad_core::{
    AssistantMessage, ContentBlock, Message, ModelRef, StopReason, StreamEvent, Timestamp,
    ToolResultMessage, Usage, now_ms,
};
use serde_json::Value;

/// 結果が記録されないまま終わったツール呼び出しに、送信時だけ付ける結果。
pub const MISSING_RESULT_TEXT: &str =
    "No result was recorded for this tool call because it was interrupted.";

/// 履歴からプロバイダーに送れる形のコピーを作る。履歴そのものは変えない。
///
/// 中断・失敗した応答は画面に残すため履歴にはそのまま置くが、途中で切れた
/// ツール引数や署名のない推論をそのまま送り返すと API が拒否する。そのため
/// 本文テキストだけを通常の応答として送り、何もなければ丸ごと外す。
/// ツール呼び出しと結果は必ず対にする。保存の途中で落ちた会話の再開や
/// `transform_context` がメッセージを間引いた場合も、ここで揃える。
pub fn sanitize_for_request(messages: &[Message]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    // 直前の応答のツール呼び出しのうち、まだ結果がないもの (id, name)。
    let mut open: Vec<(String, String)> = Vec::new();
    for message in messages {
        match message {
            Message::ToolResult(result) => {
                // 対になる呼び出しがない結果は送らない。
                if let Some(at) = open.iter().position(|(id, _)| *id == result.tool_call_id) {
                    open.remove(at);
                    let mut sent = result.clone();
                    sent.archive = None;
                    out.push(Message::ToolResult(sent));
                }
            }
            Message::User(_) => {
                close_open_calls(&mut out, &mut open);
                out.push(message.clone());
            }
            Message::Assistant(assistant) => {
                close_open_calls(&mut out, &mut open);
                if matches!(
                    assistant.stop_reason,
                    StopReason::Aborted | StopReason::Error
                ) {
                    let content: Vec<ContentBlock> = assistant
                        .content
                        .iter()
                        .filter(|block| matches!(block, ContentBlock::Text { text } if !text.trim().is_empty()))
                        .cloned()
                        .collect();
                    if content.is_empty() {
                        continue;
                    }
                    // プロバイダーが失敗した応答を読み飛ばさないよう、通常の応答として渡す。
                    // 応答が完了していないので、サーバー側の ID も引き継がない。
                    out.push(Message::Assistant(AssistantMessage {
                        content,
                        stop_reason: StopReason::Stop,
                        error: None,
                        provider_state: None,
                        ..assistant.clone()
                    }));
                } else if !assistant.content.is_empty() {
                    open = tool_calls(assistant)
                        .map(|(id, name, _)| (id.to_string(), name.to_string()))
                        .collect();
                    out.push(message.clone());
                }
            }
        }
    }
    close_open_calls(&mut out, &mut open);
    out
}

fn close_open_calls(out: &mut Vec<Message>, open: &mut Vec<(String, String)>) {
    for (id, name) in open.drain(..) {
        out.push(Message::ToolResult(ToolResultMessage {
            archive: None,
            tool_call_id: id,
            tool_name: name,
            content: vec![ContentBlock::text(MISSING_RESULT_TEXT)],
            is_error: true,
            timestamp: now_ms(),
        }));
    }
}

/// 応答に含まれるツール呼び出し (id, name, arguments)。
pub fn tool_calls(message: &AssistantMessage) -> impl Iterator<Item = (&str, &str, &Value)> {
    message.content.iter().filter_map(|block| match block {
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
        } => Some((id.as_str(), name.as_str(), arguments)),
        _ => None,
    })
}

/// 本文もツール呼び出しもない応答。推論だけが返った場合も含む。
pub(crate) fn is_empty_response(message: &AssistantMessage) -> bool {
    !message.content.iter().any(|block| match block {
        ContentBlock::Text { text } => !text.trim().is_empty(),
        ContentBlock::ToolCall { .. } | ContentBlock::Image { .. } => true,
        ContentBlock::Thinking { .. } => false,
    })
}

pub(crate) fn add_usage(total: &mut Usage, more: &Usage) {
    total.input += more.input;
    total.output += more.output;
    total.cache_read += more.cache_read;
    total.cache_write += more.cache_write;
    total.reasoning += more.reasoning;
}

#[derive(Clone, Debug)]
enum PartialBlock {
    Text(String),
    Thinking(String),
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
}

/// ストリームの差分から組み立てる途中の応答。中断やストリーム切れのときに
/// 「そこまで届いた内容」を履歴に残すために使う。
#[derive(Clone, Debug)]
pub(crate) struct PartialResponse {
    provider: String,
    model: String,
    timestamp: Timestamp,
    blocks: BTreeMap<usize, PartialBlock>,
}

impl PartialResponse {
    pub fn new(model: &ModelRef) -> Self {
        PartialResponse {
            provider: model.provider.clone(),
            model: model.id.clone(),
            timestamp: now_ms(),
            blocks: BTreeMap::new(),
        }
    }

    pub fn apply(&mut self, event: &StreamEvent) {
        match event {
            StreamEvent::TextDelta { index, delta } => {
                if let PartialBlock::Text(text) = self
                    .blocks
                    .entry(*index)
                    .or_insert_with(|| PartialBlock::Text(String::new()))
                {
                    text.push_str(delta);
                }
            }
            StreamEvent::ThinkingDelta { index, delta } => {
                if let PartialBlock::Thinking(text) = self
                    .blocks
                    .entry(*index)
                    .or_insert_with(|| PartialBlock::Thinking(String::new()))
                {
                    text.push_str(delta);
                }
            }
            StreamEvent::ToolCallStart { index, id, name } => {
                self.blocks.insert(
                    *index,
                    PartialBlock::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: String::new(),
                    },
                );
            }
            StreamEvent::ToolCallDelta { index, delta } => {
                if let Some(PartialBlock::ToolCall { arguments, .. }) = self.blocks.get_mut(index) {
                    arguments.push_str(delta);
                }
            }
            StreamEvent::Start
            | StreamEvent::Retry { .. }
            | StreamEvent::DecodeSpeed { .. }
            | StreamEvent::ToolCallEnd { .. }
            | StreamEvent::Done { .. }
            | StreamEvent::Error { .. } => {}
        }
    }

    pub fn content(&self) -> Vec<ContentBlock> {
        self.blocks
            .values()
            .map(|block| match block {
                PartialBlock::Text(text) => ContentBlock::Text { text: text.clone() },
                PartialBlock::Thinking(text) => ContentBlock::Thinking {
                    text: text.clone(),
                    signature: None,
                },
                PartialBlock::ToolCall {
                    id,
                    name,
                    arguments,
                } => ContentBlock::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: partial_arguments(arguments),
                },
            })
            .collect()
    }

    pub fn message(&self, stop_reason: StopReason, error: Option<String>) -> AssistantMessage {
        AssistantMessage {
            content: self.content(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            usage: Usage::default(),
            stop_reason,
            error,
            provider_state: None,
            timestamp: self.timestamp,
        }
    }
}

/// 途中で切れた引数は JSON にならないので、何が届いたか分かるよう文字列で残す。
/// 中断・失敗した応答のツール呼び出しは実行もせず、送り返しもしない。
fn partial_arguments(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Default::default());
    }
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ad_core::UserMessage;
    use serde_json::json;

    fn user(text: &str) -> Message {
        Message::User(UserMessage {
            content: vec![ContentBlock::text(text)],
            timestamp: 1,
        })
    }

    fn assistant(content: Vec<ContentBlock>, stop_reason: StopReason) -> Message {
        Message::Assistant(AssistantMessage {
            content,
            provider: "fake".into(),
            model: "m".into(),
            usage: Usage::default(),
            stop_reason,
            error: None,
            provider_state: Some(json!({"id": "resp"})),
            timestamp: 2,
        })
    }

    fn call(id: &str) -> ContentBlock {
        ContentBlock::ToolCall {
            id: id.into(),
            name: "t".into(),
            arguments: json!({}),
        }
    }

    fn result(id: &str) -> Message {
        Message::ToolResult(ToolResultMessage {
            archive: None,
            tool_call_id: id.into(),
            tool_name: "t".into(),
            content: vec![ContentBlock::text("ok")],
            is_error: false,
            timestamp: 3,
        })
    }

    #[test]
    fn aborted_response_is_reduced_to_its_text() {
        let thinking = ContentBlock::Thinking {
            text: "half".into(),
            signature: None,
        };
        let history = vec![
            user("a"),
            assistant(
                vec![thinking, ContentBlock::text("partial"), call("1")],
                StopReason::Aborted,
            ),
            result("1"),
            user("b"),
        ];
        let sent = sanitize_for_request(&history);
        assert_eq!(sent.len(), 3);
        let Message::Assistant(reply) = &sent[1] else {
            panic!("assistant expected")
        };
        assert_eq!(reply.content, vec![ContentBlock::text("partial")]);
        assert_eq!(reply.stop_reason, StopReason::Stop);
        assert!(reply.provider_state.is_none());
    }

    #[test]
    fn empty_failed_response_is_dropped() {
        let history = vec![user("a"), assistant(vec![], StopReason::Error), user("b")];
        assert_eq!(sanitize_for_request(&history), vec![user("a"), user("b")]);
    }

    #[test]
    fn missing_results_are_filled_and_orphans_removed() {
        let history = vec![
            result("orphan"),
            user("a"),
            assistant(vec![call("1"), call("2")], StopReason::ToolUse),
            result("2"),
            user("b"),
        ];
        let sent = sanitize_for_request(&history);
        let ids: Vec<_> = sent
            .iter()
            .filter_map(|m| match m {
                Message::ToolResult(r) => Some((r.tool_call_id.clone(), r.is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(ids, vec![("2".to_string(), false), ("1".to_string(), true)]);
        assert!(matches!(sent.last(), Some(Message::User(_))));
    }

    #[test]
    fn partial_tool_arguments_are_kept_as_text() {
        let model = ModelRef {
            provider: "fake".into(),
            id: "m".into(),
            reasoning: None,
            context_window: 1000,
            max_output: 100,
            supports_images: false,
        };
        let mut partial = PartialResponse::new(&model);
        partial.apply(&StreamEvent::ToolCallStart {
            index: 0,
            id: "1".into(),
            name: "t".into(),
        });
        partial.apply(&StreamEvent::ToolCallDelta {
            index: 0,
            delta: "{\"a\":".into(),
        });
        let ContentBlock::ToolCall { arguments, .. } = &partial.content()[0] else {
            panic!("tool call expected")
        };
        assert_eq!(arguments, &Value::String("{\"a\":".into()));
    }
}
