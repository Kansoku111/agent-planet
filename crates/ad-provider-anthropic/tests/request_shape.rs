//! What goes on the wire: history replay, thinking, caching and tools.

mod support;

use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, ModelRef, Provider, StopReason, StreamEvent,
    StreamOptions, ToolResultMessage, ToolSpec, Usage, UserMessage,
};
use ad_provider_anthropic::{AnthropicConfig, AnthropicProvider, CacheRetention};
use futures::StreamExt;
use serde_json::{Value, json};
use support::*;

fn model(id: &str, reasoning: Option<&str>) -> ModelRef {
    ModelRef {
        provider: "anthropic".into(),
        id: id.into(),
        reasoning: reasoning.map(str::to_string),
        context_window: 1_000_000,
        max_output: 64_000,
        supports_images: true,
    }
}

fn user(text: &str) -> Message {
    Message::User(UserMessage {
        content: vec![ContentBlock::text(text)],
        timestamp: 0,
    })
}

fn reply(model: &str, content: Vec<ContentBlock>, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        content,
        provider: "anthropic".into(),
        model: model.into(),
        usage: Usage::default(),
        stop_reason,
        error: None,
        provider_state: None,
        timestamp: 0,
    }
}

fn call(id: &str) -> ContentBlock {
    ContentBlock::ToolCall {
        id: id.into(),
        name: "read".into(),
        arguments: json!({"path": id}),
    }
}

fn result(id: &str, content: Vec<ContentBlock>, is_error: bool) -> Message {
    Message::ToolResult(ToolResultMessage {
        archive: None,
        tool_call_id: id.into(),
        tool_name: "read".into(),
        content,
        is_error,
        timestamp: 0,
    })
}

fn tools() -> Vec<ToolSpec> {
    ["read", "write"]
        .map(|name| ToolSpec {
            name: name.into(),
            description: format!("{name} a file"),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
        })
        .to_vec()
}

struct Sent {
    body: Value,
    betas: Vec<String>,
}

/// Runs one request against a fake server and returns what it received.
async fn send(first_party: bool, model: &ModelRef, context: &Context, options: StreamOptions) -> Sent {
    let server = FakeServer::start(vec![Reply::sse(&text_reply("ok"))]).await;
    let mut config = AnthropicConfig::new("sk-ant-test-0123456789");
    config.base_url = server.url.clone();
    config.first_party = Some(first_party);
    let provider = AnthropicProvider::new(config).unwrap();
    let events: Vec<StreamEvent> = provider
        .stream(model, context, &options, CancellationToken::new())
        .await
        .unwrap()
        .collect()
        .await;
    assert!(matches!(events.last(), Some(StreamEvent::Done { .. })), "{events:#?}");
    let request = server.requests().remove(0);
    let betas = request
        .headers
        .get("anthropic-beta")
        .map(|v| v.split(',').map(str::to_string).collect())
        .unwrap_or_default();
    Sent {
        body: request.body,
        betas,
    }
}

const CACHE: &str = r#"{"type":"ephemeral"}"#;

fn cache() -> Value {
    serde_json::from_str(CACHE).unwrap()
}

/// Number of `cache_control` markers anywhere in the body (the API allows four).
fn markers(value: &Value) -> usize {
    match value {
        Value::Object(map) => usize::from(map.contains_key("cache_control")) + map.values().map(markers).sum::<usize>(),
        Value::Array(items) => items.iter().map(markers).sum(),
        _ => 0,
    }
}

fn tool_history(model_id: &str) -> Context {
    let thought = vec![
        ContentBlock::Thinking {
            text: "考える".into(),
            signature: Some("c2ln".into()),
        },
        ContentBlock::Thinking {
            text: "[Reasoning redacted]".into(),
            signature: Some("redacted:b3BhcXVl".into()),
        },
        ContentBlock::text("読みます"),
        call("toolu_a"),
        call("toolu_b"),
    ];
    let png = ContentBlock::Image {
        media_type: "image/png".into(),
        data: "aW1n".into(),
    };
    Context {
        system_prompt: "system".into(),
        messages: vec![
            Message::User(UserMessage {
                content: vec![ContentBlock::text("見て"), png.clone()],
                timestamp: 0,
            }),
            Message::Assistant(reply(model_id, thought, StopReason::ToolUse)),
            result(
                "toolu_a",
                vec![ContentBlock::text("中身"), ContentBlock::text("続き")],
                false,
            ),
            result("toolu_b", vec![png], true),
        ],
        tools: tools(),
    }
}

#[tokio::test]
async fn history_is_replayed_to_the_same_model_with_cache_markers() {
    let sent = send(
        false,
        &model("claude-haiku-4-5", Some("low")),
        &tool_history("claude-haiku-4-5"),
        StreamOptions::default(),
    )
    .await;
    let image = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aW1n"}});
    assert_eq!(
        sent.body["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "見て"}, image]},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "考える", "signature": "c2ln"},
                {"type": "redacted_thinking", "data": "b3BhcXVl"},
                {"type": "text", "text": "読みます"},
                {"type": "tool_use", "id": "toolu_a", "name": "read", "input": {"path": "toolu_a"}},
                {"type": "tool_use", "id": "toolu_b", "name": "read", "input": {"path": "toolu_b"}},
            ]},
            // Both results go in one user message.
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_a", "content": "中身\n続き", "is_error": false},
                {"type": "tool_result", "tool_use_id": "toolu_b", "is_error": true, "cache_control": cache(),
                 "content": [{"type": "text", "text": "(see attached image)"}, image]},
            ]},
        ])
    );
    assert_eq!(
        sent.body["system"],
        json!([{"type": "text", "text": "system", "cache_control": cache()}])
    );
    assert_eq!(sent.body["tools"][0].get("cache_control"), None);
    assert_eq!(sent.body["tools"][1]["cache_control"], cache());
    assert_eq!(sent.body["tools"][0]["input_schema"]["required"], json!(["path"]));
    assert_eq!(sent.body["tools"][0].get("eager_input_streaming"), None);
    assert_eq!(markers(&sent.body), 3);
    assert_eq!(sent.body["stream"], json!(true));
    assert_eq!(sent.body["model"], json!("claude-haiku-4-5"));
}

#[tokio::test]
async fn cache_retention_can_be_long_or_off() {
    let context = tool_history("claude-haiku-4-5");
    let model = model("claude-haiku-4-5", None);
    let long = StreamOptions {
        extra: json!({"cache_retention": "long"}),
        ..Default::default()
    };
    let sent = send(false, &model, &context, long).await;
    assert_eq!(
        sent.body["system"][0]["cache_control"],
        json!({"type": "ephemeral", "ttl": "1h"})
    );
    assert_eq!(markers(&sent.body), 3);
    let none = StreamOptions {
        extra: json!({"cache_retention": CacheRetention::None, "unknown_key": 1}),
        ..Default::default()
    };
    assert_eq!(markers(&send(false, &model, &context, none).await.body), 0);
}

#[tokio::test]
async fn another_models_thinking_becomes_text_and_redacted_blocks_are_dropped() {
    let mut context = tool_history("claude-opus-4-8");
    let Message::Assistant(first) = &mut context.messages[1] else {
        unreachable!()
    };
    // An id from another provider.
    first.content[3] = call("call_1|fc_2");
    first.content.truncate(4);
    context.messages.truncate(3);
    let Message::ToolResult(answer) = &mut context.messages[2] else {
        unreachable!()
    };
    answer.tool_call_id = "call_1|fc_2".into();

    let sent = send(
        false,
        &model("claude-haiku-4-5", None),
        &context,
        StreamOptions::default(),
    )
    .await;
    assert_eq!(
        sent.body["messages"][1]["content"],
        json!([
            {"type": "text", "text": "考える"},
            {"type": "text", "text": "読みます"},
            {"type": "tool_use", "id": "call_1_fc_2", "name": "read", "input": {"path": "call_1|fc_2"}},
        ])
    );
    assert_eq!(sent.body["messages"][2]["content"][0]["tool_use_id"], "call_1_fc_2");
}

#[tokio::test]
async fn incomplete_history_is_repaired() {
    let context = Context {
        system_prompt: "  ".into(),
        messages: vec![
            user("one"),
            // Cut off: neither it nor its results are sent.
            Message::Assistant(reply("claude-haiku-4-5", vec![call("toolu_lost")], StopReason::Aborted)),
            result("toolu_lost", vec![ContentBlock::text("late")], false),
            Message::Assistant(reply(
                "claude-haiku-4-5",
                vec![call("toolu_1"), call("toolu_2")],
                StopReason::ToolUse,
            )),
            result("toolu_2", vec![ContentBlock::text("  ")], true),
            result("toolu_unknown", vec![ContentBlock::text("stray")], false),
            user("two"),
            Message::User(UserMessage {
                content: vec![ContentBlock::text(" ")],
                timestamp: 0,
            }),
        ],
        tools: vec![],
    };
    let sent = send(
        false,
        &model("claude-haiku-4-5", None),
        &context,
        StreamOptions::default(),
    )
    .await;
    assert_eq!(
        sent.body["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "one"}]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {"path": "toolu_1"}},
                {"type": "tool_use", "id": "toolu_2", "name": "read", "input": {"path": "toolu_2"}},
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_2", "content": "(no output)", "is_error": true},
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "No result provided", "is_error": true},
            ]},
            {"role": "user", "content": [{"type": "text", "text": "two", "cache_control": cache()}]},
        ])
    );
    assert_eq!(sent.body.get("system"), None);
    assert_eq!(sent.body.get("tools"), None);
}

#[tokio::test]
async fn unreadable_arguments_from_another_provider_are_wrapped_once() {
    let broken = ContentBlock::ToolCall {
        id: "call_1".into(),
        name: "read".into(),
        arguments: json!("{\"path\":"),
    };
    let context = Context {
        messages: vec![
            user("q"),
            Message::Assistant(reply("some-model", vec![broken], StopReason::ToolUse)),
            result("call_1", vec![ContentBlock::text("bad arguments")], true),
        ],
        ..Default::default()
    };
    let sent = send(
        false,
        &model("claude-haiku-4-5", None),
        &context,
        StreamOptions::default(),
    )
    .await;
    assert_eq!(
        sent.body["messages"][1]["content"][0]["input"],
        json!({"INVALID_JSON": "{\"path\":"})
    );
}

#[tokio::test]
async fn models_without_images_get_a_placeholder() {
    let mut model = model("claude-haiku-4-5", None);
    model.supports_images = false;
    let sent = send(
        false,
        &model,
        &tool_history("claude-haiku-4-5"),
        StreamOptions::default(),
    )
    .await;
    assert_eq!(
        sent.body["messages"][0]["content"][1],
        json!({"type": "text", "text": "(image omitted: model does not support images)"})
    );
    assert_eq!(
        sent.body["messages"][2]["content"][1]["content"],
        "(tool image omitted: model does not support images)"
    );
    assert!(!sent.body.to_string().contains("aW1n"));
}

#[tokio::test]
async fn budget_thinking() {
    let context = Context {
        messages: vec![user("q")],
        ..Default::default()
    };
    let options = || StreamOptions {
        max_tokens: Some(1000),
        temperature: Some(0.2),
        ..Default::default()
    };

    let on = send(false, &model("claude-haiku-4-5", Some("medium")), &context, options()).await;
    // The budget comes on top of the requested output, and 1024 tokens of the
    // total stay reserved for the answer.
    assert_eq!(
        on.body["thinking"],
        json!({"type": "enabled", "budget_tokens": 8168, "display": "summarized"})
    );
    assert_eq!(on.body["max_tokens"], 9192);
    assert_eq!(on.body.get("temperature"), None);
    assert_eq!(on.body.get("output_config"), None);
    assert_eq!(on.betas, ["interleaved-thinking-2025-05-14"]);

    let off = send(false, &model("claude-haiku-4-5", None), &context, options()).await;
    assert_eq!(off.body["thinking"], json!({"type": "disabled"}));
    assert_eq!(off.body["max_tokens"], 1000);
    assert_eq!(off.body["temperature"], json!(0.2));
    assert!(off.betas.is_empty());

    // The model limit wins; the answer keeps at least 1024 tokens.
    let mut small = model("claude-haiku-4-5", Some("high"));
    small.max_output = 4096;
    let capped = send(false, &small, &context, StreamOptions::default()).await;
    assert_eq!(capped.body["max_tokens"], 4096);
    assert_eq!(capped.body["thinking"]["budget_tokens"], 3072);

    let custom = StreamOptions {
        extra: json!({"thinking_budget": 3000}),
        ..Default::default()
    };
    let sent = send(false, &model("claude-haiku-4-5", Some("low")), &context, custom).await;
    assert_eq!(sent.body["thinking"]["budget_tokens"], 3000);
}

#[tokio::test]
async fn adaptive_thinking_sends_the_effort_as_asked() {
    let context = Context {
        messages: vec![user("q")],
        ..Default::default()
    };
    let options = || StreamOptions {
        temperature: Some(0.2),
        ..Default::default()
    };

    for (reasoning, effort) in [("minimal", "low"), ("xhigh", "xhigh"), ("max", "max")] {
        let sent = send(false, &model("claude-opus-4-8", Some(reasoning)), &context, options()).await;
        assert_eq!(
            sent.body["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
        assert_eq!(sent.body["output_config"], json!({"effort": effort}));
        assert_eq!(sent.body.get("temperature"), None);
        assert_eq!(sent.body["max_tokens"], 64_000);
        assert!(sent.betas.is_empty());
    }

    let off = send(false, &model("claude-opus-4-8", Some("off")), &context, options()).await;
    assert_eq!(off.body["thinking"], json!({"type": "disabled"}));
    // This model rejects sampling parameters whether it thinks or not.
    assert_eq!(off.body.get("temperature"), None);

    // Thinking cannot be disabled here, so nothing is said about it.
    let always = send(false, &model("claude-fable-5-2", None), &context, options()).await;
    assert_eq!(always.body.get("thinking"), None);
    assert_eq!(always.body.get("output_config"), None);

    // Asking for "off" there means the least effort, not the default one.
    let asked_off = send(false, &model("claude-fable-5-2", Some("off")), &context, options()).await;
    assert_eq!(asked_off.body.get("thinking"), None);
    assert_eq!(asked_off.body["output_config"], json!({"effort": "low"}));
    let per_message = send(true, &model("claude-sonnet-5-5", Some("off")), &context, options()).await;
    assert_eq!(
        per_message.body["messages"][1]["output_config"],
        json!({"effort": "low"})
    );
    let unspecified = send(true, &model("claude-sonnet-5-5", None), &context, options()).await;
    assert_eq!(
        unspecified.body["messages"][1]["output_config"],
        json!({"effort": "high"})
    );

    // The first-party endpoint is asked to drop, not reject, mismatched blocks.
    let checked = send(true, &model("claude-fable-5-2", Some("high")), &context, options()).await;
    assert_eq!(
        checked.body["thinking"]["block_binding"],
        json!({"prefix_mismatch_behavior": "drop_block"})
    );
    assert_eq!(checked.betas, ["thinking-binding-controls-2026-08-01"]);

    // An unknown model of a compatible endpoint gets no thinking field.
    let unknown = send(false, &model("glm-4.6", None), &context, options()).await;
    assert_eq!(unknown.body.get("thinking"), None);
    assert_eq!(unknown.body["temperature"], json!(0.2));

    let omitted = StreamOptions {
        extra: json!({"thinking_display": "omitted"}),
        ..Default::default()
    };
    let sent = send(false, &model("claude-opus-4-8", Some("low")), &context, omitted).await;
    assert_eq!(sent.body["thinking"]["display"], "omitted");
}

#[tokio::test]
async fn effort_travels_per_message_so_that_changing_it_keeps_the_cache() {
    let model_id = "claude-sonnet-5-5";
    let mut earlier = reply(model_id, vec![ContentBlock::text("a1")], StopReason::Stop);
    earlier.provider_state = Some(json!({"effort": "low", "response_id": "msg_0"}));
    let context = Context {
        system_prompt: "system".into(),
        messages: vec![user("q1"), Message::Assistant(earlier), user("q2")],
        tools: tools(),
    };
    let sent = send(true, &model(model_id, Some("max")), &context, StreamOptions::default()).await;
    let effort = |level: &str| json!({"role": "system", "content": [], "output_config": {"effort": level}});
    assert_eq!(
        sent.body["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "q1"}]},
            effort("low"),
            {"role": "assistant", "content": [{"type": "text", "text": "a1"}]},
            {"role": "user", "content": [{"type": "text", "text": "q2", "cache_control": cache()}]},
            effort("max"),
        ])
    );
    assert_eq!(sent.body["output_config"], json!({"effort": "high"}));
    assert_eq!(
        sent.body["thinking"],
        json!({"type": "adaptive", "display": "summarized", "block_binding": {"prefix_mismatch_behavior": "drop_block"}})
    );
    assert_eq!(
        sent.betas,
        [
            "mid-conversation-output-config-2026-07-01",
            "thinking-binding-controls-2026-08-01"
        ]
    );
    assert_eq!(sent.body["tools"][0]["eager_input_streaming"], json!(true));

    // A compatible endpoint gets the plain form.
    let plain = send(false, &model(model_id, Some("max")), &context, StreamOptions::default()).await;
    assert_eq!(plain.body["messages"].as_array().unwrap().len(), 3);
    assert_eq!(plain.body["output_config"], json!({"effort": "max"}));
    assert!(plain.betas.is_empty());
}

#[tokio::test]
async fn the_effort_of_a_reply_is_recorded_for_later_requests() {
    let server = FakeServer::start(vec![Reply::sse(&text_reply("ok"))]).await;
    let mut config = AnthropicConfig::new("sk-ant-test-0123456789");
    config.base_url = server.url.clone();
    config.first_party = Some(true);
    config.headers = vec![(
        "Anthropic-Beta".into(),
        "extra-beta-1, thinking-binding-controls-2026-08-01".into(),
    )];
    let events: Vec<StreamEvent> = AnthropicProvider::new(config)
        .unwrap()
        .stream(
            &model("claude-haiku-5-5", Some("low")),
            &Context {
                messages: vec![user("q")],
                ..Default::default()
            },
            &StreamOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .collect()
        .await;
    let Some(StreamEvent::Done { message }) = events.last() else {
        panic!("{events:#?}")
    };
    assert_eq!(message.provider_state.as_ref().unwrap()["effort"], "low");
    assert_eq!(
        server.requests()[0].headers["anthropic-beta"],
        "mid-conversation-output-config-2026-07-01,thinking-binding-controls-2026-08-01,extra-beta-1"
    );
}

#[tokio::test]
async fn a_rejected_thinking_signature_is_retried_without_earlier_thinking() {
    let rejection = "messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation.";
    let server = FakeServer::start(vec![
        Reply::error(400, "invalid_request_error", rejection),
        Reply::sse(&text_reply("ok")),
    ])
    .await;
    let mut config = AnthropicConfig::new("sk-ant-test-0123456789");
    config.base_url = server.url.clone();
    let events: Vec<StreamEvent> = AnthropicProvider::new(config)
        .unwrap()
        .stream(
            &model("claude-haiku-4-5", Some("low")),
            &tool_history("claude-haiku-4-5"),
            &StreamOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .collect()
        .await;
    assert!(matches!(events.last(), Some(StreamEvent::Done { .. })), "{events:#?}");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let kinds = |body: &Value| -> Vec<String> {
        body["messages"][1]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        kinds(&requests[0].body),
        ["thinking", "redacted_thinking", "text", "tool_use", "tool_use"]
    );
    assert_eq!(kinds(&requests[1].body), ["text", "tool_use", "tool_use"]);

    // Nothing to strip: the error is reported once.
    let server = FakeServer::start(vec![Reply::error(400, "invalid_request_error", rejection)]).await;
    let mut config = AnthropicConfig::new("sk-ant-test-0123456789");
    config.base_url = server.url.clone();
    let events: Vec<StreamEvent> = AnthropicProvider::new(config)
        .unwrap()
        .stream(
            &model("claude-haiku-4-5", None),
            &Context {
                messages: vec![user("q")],
                ..Default::default()
            },
            &StreamOptions::default(),
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .collect()
        .await;
    assert!(matches!(events.last(), Some(StreamEvent::Error { .. })));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn no_server_side_model_fallback_is_ever_requested() {
    // The old app's SDK catalog added one for this model; the answer would then
    // come from, and be billed as, another model (docs/spec/features.md).
    let context = Context {
        messages: vec![user("q")],
        tools: tools(),
        ..Default::default()
    };
    for id in [
        "claude-fable-5",
        "claude-fable-5-2",
        "claude-opus-5-5",
        "claude-sonnet-5-5",
    ] {
        let sent = send(true, &model(id, Some("high")), &context, StreamOptions::default()).await;
        assert_eq!(sent.body.get("fallbacks"), None, "{id}");
        assert!(
            !sent.betas.iter().any(|b| b.contains("fallback")),
            "{id}: {:?}",
            sent.betas
        );
    }
}

#[tokio::test]
async fn tool_choice_and_context_limits() {
    let context = Context {
        messages: vec![user("q")],
        tools: tools(),
        system_prompt: String::new(),
    };
    let options = StreamOptions {
        extra: json!({"tool_choice": "none"}),
        ..Default::default()
    };
    let sent = send(false, &model("claude-haiku-4-5", None), &context, options).await;
    assert_eq!(sent.body["tool_choice"], json!({"type": "none"}));

    // Output is kept inside the context window.
    let mut tight = model("claude-haiku-4-5", None);
    tight.context_window = 20_000;
    let long = Context {
        messages: vec![user(&"a".repeat(40_000))],
        ..Default::default()
    };
    let sent = send(false, &tight, &long, StreamOptions::default()).await;
    let max_tokens = sent.body["max_tokens"].as_u64().unwrap();
    assert!((5_000..=6_000).contains(&max_tokens), "{max_tokens}");

    // An invalid option is rejected while the request is built.
    let invalid = StreamOptions {
        extra: json!({"cache_retention": "forever"}),
        ..Default::default()
    };
    let server = FakeServer::start(vec![]).await;
    let mut config = AnthropicConfig::new("sk-ant-test-0123456789");
    config.base_url = server.url.clone();
    let error = AnthropicProvider::new(config)
        .unwrap()
        .stream(
            &model("claude-haiku-4-5", None),
            &context,
            &invalid,
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert!(format!("{error:#}").contains("invalid Anthropic options"), "{error:#}");
    assert!(server.requests().is_empty());
}
