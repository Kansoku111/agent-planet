//! What is sent and how replies are read.

mod support;

use std::collections::BTreeSet;

use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, Provider, StopReason, StreamEvent,
    StreamOptions, ToolResultMessage, ToolSpec, Usage, UserMessage,
};
use ad_provider_chat::{ApiKey, ChatProvider, ReasoningReplay, local, presets};
use serde_json::{Value, json};
use support::*;

fn keys(value: &Value) -> BTreeSet<&str> {
    value.as_object().unwrap().keys().map(String::as_str).collect()
}

fn read_tool() -> ToolSpec {
    ToolSpec {
        name: "read".into(),
        description: "Read a file".into(),
        parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
    }
}

#[tokio::test]
async fn deepseek_request_and_reply() {
    let server = Server::start(vec![Reply::sse(&[
        delta(json!({ "role": "assistant", "content": "", "reasoning_content": "" })),
        delta(json!({ "reasoning_content": "考え" })),
        delta(json!({ "reasoning_content": "中" })),
        text("こん"),
        text("にちは"),
        data(json!({
            "model": "deepseek-flash",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            "usage": {
                "prompt_tokens": 100, "completion_tokens": 30, "prompt_cache_hit_tokens": 60,
                "prompt_cache_miss_tokens": 40,
                "completion_tokens_details": { "reasoning_tokens": 12 }
            }
        })),
        done(),
    ])])
    .await;
    let provider = provider_at(&server.url, presets::deepseek());
    let mut model = model("deepseek", "deepseek-flash");
    model.reasoning = Some("high".into());
    let mut context = context("やあ");
    context.tools = vec![read_tool()];
    let options = StreamOptions {
        session_id: Some("session-1".into()),
        ..StreamOptions::default()
    };
    let run = collect(
        provider
            .stream(&model, &context, &options, CancellationToken::new())
            .await
            .unwrap(),
    )
    .await;

    assert_eq!(run.message.stop_reason, StopReason::Stop);
    assert_eq!(
        run.message.content,
        [
            ContentBlock::Thinking {
                text: "考え中".into(),
                signature: None
            },
            ContentBlock::text("こんにちは")
        ]
    );
    assert_eq!(
        run.message.usage,
        Usage {
            input: 40,
            output: 30,
            cache_read: 60,
            cache_write: 0,
            reasoning: 12
        }
    );
    assert_eq!(
        run.message.provider_state,
        Some(json!({ "reasoning_field": "reasoning_content" }))
    );
    assert_eq!(
        (run.message.provider.as_str(), run.message.model.as_str()),
        ("deepseek", "deepseek-flash")
    );

    let seen = server.requests().remove(0);
    assert_eq!(
        (seen.method.as_str(), seen.path.as_str()),
        ("POST", "/v1/chat/completions")
    );
    // Everything sent is listed here: no session log, plugin list, user id or
    // other telemetry may be added (see AGENTS.md).
    assert_eq!(
        keys(&seen.body),
        BTreeSet::from([
            "model",
            "messages",
            "stream",
            "stream_options",
            "max_tokens",
            "tools",
            "thinking",
            "reasoning_effort"
        ])
    );
    assert_eq!(
        seen.headers.keys().map(String::as_str).collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "accept",
            "authorization",
            "content-length",
            "content-type",
            "host",
            "user-agent"
        ])
    );
    assert_eq!(seen.headers["authorization"], format!("Bearer {KEY}"));
    assert!(seen.headers["user-agent"].starts_with("agent-desk/"));
    assert_eq!(seen.body["thinking"], json!({ "type": "enabled" }));
    assert_eq!(seen.body["reasoning_effort"], "high");
    assert_eq!(seen.body["max_tokens"], 4000);
    assert_eq!(seen.body["stream_options"], json!({ "include_usage": true }));
    assert_eq!(
        seen.body["messages"],
        json!([{ "role": "system", "content": "be brief" }, { "role": "user", "content": "やあ" }])
    );
    assert_eq!(seen.body["tools"][0]["function"]["name"], "read");
}

#[tokio::test]
async fn the_reasoning_choice_decides_the_thinking_fields() {
    let server = Server::start(vec![hello(), hello()]).await;
    let provider = provider_at(&server.url, presets::deepseek());
    let mut model = model("deepseek", "deepseek-v4-pro");

    run(&provider, &model).await;
    model.reasoning = Some("off".into());
    run(&provider, &model).await;
    model.reasoning = Some("medium".into());
    let refused = provider
        .stream(
            &model,
            &context("hi"),
            &StreamOptions::default(),
            CancellationToken::new(),
        )
        .await;
    assert!(refused.err().unwrap().to_string().contains("medium"));

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "an unsupported level is refused before sending");
    assert!(
        requests[0].body.get("thinking").is_none(),
        "no choice keeps the server default"
    );
    assert!(requests[0].body.get("reasoning_effort").is_none());
    assert_eq!(requests[1].body["thinking"], json!({ "type": "disabled" }));
    assert!(requests[1].body.get("reasoning_effort").is_none());
}

#[tokio::test]
async fn local_server_needs_no_key_and_opts_models_into_reasoning_effort() {
    let server = Server::start(vec![hello(), hello(), hello()]).await;
    let mut config = presets::local_llm(&server.url);
    config
        .models
        .insert("thinker:8b".into(), presets::reasoning_effort_model());
    let provider = ChatProvider::new(config, ApiKey::none()).unwrap();

    let mut plain = model("local-llm", "qwen3:8b");
    plain.reasoning = Some("high".into());
    plain.supports_images = true;
    let mut with_image = context("look");
    with_image.messages = vec![Message::User(UserMessage {
        content: vec![
            ContentBlock::text("look"),
            ContentBlock::Image {
                media_type: "image/png".into(),
                data: "AAAA".into(),
            },
        ],
        timestamp: 0,
    })];
    run_with(&provider, &plain, &with_image).await;
    let mut thinker = model("local-llm", "thinker:8b");
    thinker.reasoning = Some("low".into());
    run(&provider, &thinker).await;
    thinker.reasoning = Some("off".into());
    run(&provider, &thinker).await;

    let requests = server.requests();
    assert!(!requests[0].headers.contains_key("authorization"));
    assert!(requests[0].body.get("reasoning_effort").is_none());
    assert!(requests[0].body.get("thinking").is_none());
    assert_eq!(
        requests[0].body["messages"][1]["content"][1]["image_url"]["url"], "data:image/png;base64,AAAA",
        "local servers get images by default"
    );
    assert_eq!(requests[1].body["reasoning_effort"], "low");
    assert_eq!(requests[2].body["reasoning_effort"], "none");
}

#[tokio::test]
async fn only_local_streams_report_positive_decode_rates_including_usage_only_chunks() {
    let response = || {
        Reply::sse(&[
            text("a"),
            data(json!({ "timings": { "predicted_per_second": 0 } })),
            data(json!({ "timings": { "predicted_per_second": "fast" } })),
            data(json!({ "choices": [{ "delta": { "content": "b" } }],
            "timings": { "predicted_per_second": 52.6 } })),
            finish("stop"),
            data(json!({ "choices": [], "usage": { "completion_tokens": 2 },
            "timings": { "predicted_per_second": 48.3 } })),
            done(),
        ])
    };
    let server = Server::start(vec![response(), response()]).await;
    for config in [presets::local_llm(&server.url), presets::deepseek()] {
        let model = model(&config.id, "m");
        let output = run(&provider_at(&server.url, config), &model).await;
        assert_eq!(output.message.usage.output, 2);
        let rates: Vec<_> = output
            .events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::DecodeSpeed { tokens_per_second } => Some(*tokens_per_second),
                _ => None,
            })
            .collect();
        if model.provider == "local-llm" {
            assert_eq!(rates, [52.6, 48.3]);
        } else {
            assert!(rates.is_empty());
        }
    }
    assert!(
        server
            .requests()
            .iter()
            .all(|r| r.body.get("timings_per_token").is_none())
    );
}

#[tokio::test]
async fn vendor_headers_and_per_model_dialects() {
    let server = Server::start(vec![hello(), hello(), hello()]).await;
    let options = StreamOptions {
        session_id: Some("task-42".into()),
        ..StreamOptions::default()
    };
    let send = async |provider: &ChatProvider, model: ad_core::ModelRef| {
        collect(
            provider
                .stream(&model, &context("hi"), &options, CancellationToken::new())
                .await
                .unwrap(),
        )
        .await;
    };

    let go = provider_at(&server.url, presets::opencode_go());
    let mut qwen = model("opencode-go", "qwen3.6-plus");
    qwen.reasoning = Some("high".into());
    send(&go, qwen).await;
    let mut hy = model("opencode-go", "hy3");
    hy.reasoning = Some("off".into());
    send(&go, hy).await;
    let command = provider_at(&server.url, presets::command_code(true));
    let mut gpt = model("command-code", "gpt-6-luna");
    gpt.reasoning = Some("low".into());
    send(&command, gpt).await;

    let requests = server.requests();
    assert_eq!(requests[0].headers["x-opencode-session"], "task-42");
    assert_eq!(requests[0].body["enable_thinking"], true);
    assert_eq!(requests[0].body["reasoning_effort"], "high");
    assert_eq!(requests[1].body["reasoning_effort"], "none");
    assert!(!requests[2].headers.contains_key("x-opencode-session"));
    assert_eq!(requests[2].headers["x-cmd-zdr"], "1");
    assert_eq!(requests[2].body["reasoning_effort"], "low");
    assert!(requests[2].body.get("thinking").is_none());
    assert!(requests[2].body.get("store").is_none());
}

#[tokio::test]
async fn tool_calls_split_over_chunks_and_network_reads() {
    let stream = [
        delta(json!({ "content": "調べます" })),
        delta(json!({ "tool_calls": [
            { "index": 0, "id": "call_a", "type": "function", "function": { "name": "read", "arguments": "" } }
        ] })),
        delta(json!({ "tool_calls": [{ "index": 0, "function": { "arguments": "{\"path\":" } }] })),
        delta(json!({ "tool_calls": [
            { "index": 1, "id": "call_b", "type": "function", "function": { "name": "grep", "arguments": "{\"q\"" } }
        ] })),
        delta(json!({ "tool_calls": [{ "index": 0, "function": { "arguments": "\"メモ.txt\"}" } }] })),
        delta(json!({ "tool_calls": [{ "index": 1, "function": { "arguments": ":\"x\"}" } }] })),
        finish("tool_calls"),
        done(),
    ]
    .concat()
    .into_bytes();
    // Cut the response in small pieces, also inside Japanese characters.
    let steps = stream
        .chunks(7)
        .flat_map(|piece| [Step::Send(piece.to_vec()), Step::Sleep(1)])
        .collect();
    let server = Server::start(vec![Reply::steps(steps)]).await;
    let provider = provider_at(&server.url, presets::deepseek());
    let run = run(&provider, &model("deepseek", "deepseek-flash")).await;

    assert_eq!(run.message.stop_reason, StopReason::ToolUse);
    assert_eq!(
        run.message.content,
        [
            ContentBlock::text("調べます"),
            ContentBlock::ToolCall {
                id: "call_a".into(),
                name: "read".into(),
                arguments: json!({ "path": "メモ.txt" })
            },
            ContentBlock::ToolCall {
                id: "call_b".into(),
                name: "grep".into(),
                arguments: json!({ "q": "x" })
            },
        ]
    );
    let ends: Vec<usize> = run
        .events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::ToolCallEnd { index } => Some(*index),
            _ => None,
        })
        .collect();
    assert_eq!(ends, [1, 2]);
}

fn calls(message: &AssistantMessage) -> Vec<(&str, &str, &Value)> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolCall { id, name, arguments } => Some((id.as_str(), name.as_str(), arguments)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn irregular_tool_calls_are_kept_apart() {
    let call = |value: Value| delta(json!({ "tool_calls": [value] }));
    let server = Server::start(vec![
        // Every parallel call numbered 0; "stop" instead of "tool_calls".
        Reply::sse(&[
            call(json!({ "index": 0, "id": "a", "function": { "name": "read", "arguments": "{\"n\":1}" } })),
            call(json!({ "index": 0, "id": "b", "function": { "name": "read", "arguments": "{\"n\":2}" } })),
            finish("stop"),
            done(),
        ]),
        // No index: continuation fragments carry only arguments.
        Reply::sse(&[
            call(json!({ "id": "a", "function": { "name": "read", "arguments": "{\"n\"" } })),
            call(json!({ "function": { "arguments": ":1}" } })),
            call(json!({ "id": "b", "function": { "name": "ls", "arguments": { "n": 2 } } })),
            finish("tool_calls"),
            done(),
        ]),
        // The name comes first and the id later; the second call never gets one,
        // and a repeated id gets a new one.
        Reply::sse(&[
            call(json!({ "index": 0, "function": { "name": "read" } })),
            call(json!({ "index": 0, "id": "late", "function": { "arguments": "{}" } })),
            call(json!({ "index": 1, "function": { "name": "ls" } })),
            call(json!({ "index": 2, "id": "late", "function": { "name": "grep", "arguments": "{}" } })),
            finish("tool_calls"),
            done(),
        ]),
        // Broken and truncated arguments stay a string.
        Reply::sse(&[
            call(json!({ "index": 0, "id": "a", "function": { "name": "write", "arguments": "{\"content\":\"hal" } })),
            finish("length"),
            done(),
        ]),
    ])
    .await;
    let provider = provider_at(&server.url, presets::local_llm(&server.url));
    let model = model("local-llm", "m");

    let first = run(&provider, &model).await.message;
    assert_eq!(first.stop_reason, StopReason::ToolUse);
    assert_eq!(
        calls(&first),
        [("a", "read", &json!({ "n": 1 })), ("b", "read", &json!({ "n": 2 }))]
    );

    let second = run(&provider, &model).await.message;
    assert_eq!(
        calls(&second),
        [("a", "read", &json!({ "n": 1 })), ("b", "ls", &json!({ "n": 2 }))]
    );

    let third = run(&provider, &model).await.message;
    let third = calls(&third);
    assert_eq!(
        third.iter().map(|c| c.1).collect::<BTreeSet<_>>(),
        BTreeSet::from(["read", "ls", "grep"])
    );
    assert_eq!(third.iter().map(|c| c.0).collect::<BTreeSet<_>>().len(), 3, "{third:?}");
    assert!(third.iter().any(|c| c.0 == "late" && c.1 == "read"));

    let fourth = run(&provider, &model).await.message;
    assert_eq!(fourth.stop_reason, StopReason::Length);
    assert_eq!(calls(&fourth)[0].2, &json!("{\"content\":\"hal"));
}

#[tokio::test]
async fn usage_and_reasoning_are_found_where_each_server_puts_them() {
    let server = Server::start(vec![
        // OpenAI style: a separate usage chunk with no choices.
        Reply::sse(&[
            delta(json!({ "reasoning": "r", "reasoning_text": "r" })),
            text("a"),
            finish("stop"),
            data(json!({ "choices": [], "usage": {
                "prompt_tokens": 50, "completion_tokens": 5,
                "prompt_tokens_details": { "cached_tokens": 20, "cache_write_tokens": 10 } } })),
            done(),
        ]),
        // Moonshot style: usage inside the choice, cache hits at the top level.
        Reply::sse(&[
            text("a"),
            data(json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop",
                "usage": { "prompt_tokens": 9, "completion_tokens": 2, "cached_tokens": 4, "reasoning_tokens": 1 } }] })),
            done(),
        ]),
    ])
    .await;
    let provider = provider_at(&server.url, presets::opencode_go());
    let model = model("opencode-go", "glm-5.1");
    let first = run(&provider, &model).await.message;
    assert_eq!(
        first.usage,
        Usage {
            input: 20,
            output: 5,
            cache_read: 20,
            cache_write: 10,
            reasoning: 0
        }
    );
    assert_eq!(
        first.content[0],
        ContentBlock::Thinking {
            text: "r".into(),
            signature: None
        }
    );
    assert_eq!(first.provider_state, Some(json!({ "reasoning_field": "reasoning" })));
    let second = run(&provider, &model).await.message;
    assert_eq!(
        second.usage,
        Usage {
            input: 5,
            output: 2,
            cache_read: 4,
            cache_write: 0,
            reasoning: 1
        }
    );
}

fn assistant(provider: &str, model: &str, stop_reason: StopReason, content: Vec<ContentBlock>) -> Message {
    Message::Assistant(AssistantMessage {
        content,
        provider: provider.into(),
        model: model.into(),
        usage: Usage::default(),
        stop_reason,
        error: None,
        provider_state: None,
        timestamp: 0,
    })
}

fn tool_call(id: &str, arguments: Value) -> ContentBlock {
    ContentBlock::ToolCall {
        id: id.into(),
        name: "read".into(),
        arguments,
    }
}

fn tool_result(id: &str, content: Vec<ContentBlock>) -> Message {
    Message::ToolResult(ToolResultMessage {
        archive: None,
        tool_call_id: id.into(),
        tool_name: "read".into(),
        content,
        is_error: false,
        timestamp: 0,
    })
}

#[tokio::test]
async fn replays_a_history_the_server_accepts() {
    let server = Server::start(vec![hello(), hello()]).await;
    let thinking = |text: &str| ContentBlock::Thinking {
        text: text.into(),
        signature: None,
    };
    let image = || ContentBlock::Image {
        media_type: "image/png".into(),
        data: "AAAA".into(),
    };
    let history = vec![
        user("start"),
        // Same model: reasoning goes back as reasoning_content.
        assistant(
            "deepseek",
            "deepseek-flash",
            StopReason::ToolUse,
            vec![
                thinking("plan"),
                tool_call("call_1", json!({ "path": "a.png" })),
                tool_call("call_2", json!("{\"broken")),
            ],
        ),
        tool_result("call_1", vec![image()]),
        tool_result("call_2", vec![ContentBlock::text("invalid arguments")]),
        // A failed turn and a result that belongs to it are dropped.
        assistant(
            "deepseek",
            "deepseek-flash",
            StopReason::Error,
            vec![tool_call("call_err", json!({}))],
        ),
        tool_result("call_err", vec![ContentBlock::text("never ran")]),
        // Another model: reasoning becomes text, the long id is rewritten and
        // the missing result is filled in.
        assistant(
            "openai-codex",
            "gpt-6-luna",
            StopReason::ToolUse,
            vec![
                thinking("other thoughts. "),
                ContentBlock::text("answer"),
                tool_call("call_x|fc_0123456789012345678901234567890123456789+/=", json!({})),
            ],
        ),
        user("continue"),
        assistant(
            "deepseek",
            "deepseek-flash",
            StopReason::Stop,
            vec![ContentBlock::text("no thinking here")],
        ),
        user("end"),
    ];
    let context = Context {
        system_prompt: String::new(),
        messages: history,
        tools: Vec::new(),
    };
    let provider = provider_at(&server.url, presets::deepseek());
    let mut seeing = model("deepseek", "deepseek-flash");
    seeing.supports_images = true;
    run_with(&provider, &seeing, &context).await;
    run_with(&provider, &model("deepseek", "deepseek-flash"), &context).await;

    let requests = server.requests();
    let messages = requests[0].body["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(
        roles,
        [
            "user",
            "assistant",
            "tool",
            "tool",
            "user",
            "assistant",
            "tool",
            "user",
            "assistant",
            "user"
        ]
    );
    assert_eq!(messages[1]["content"], Value::Null);
    assert_eq!(messages[1]["reasoning_content"], "plan");
    assert_eq!(
        messages[1]["tool_calls"][0]["function"]["arguments"],
        r#"{"path":"a.png"}"#
    );
    assert_eq!(messages[1]["tool_calls"][1]["function"]["arguments"], "{}");
    assert_eq!(
        messages[2],
        json!({ "role": "tool", "tool_call_id": "call_1", "content": "(see attached image)" })
    );
    assert_eq!(messages[4]["content"][0]["text"], "Attached image(s) from tool result:");
    assert_eq!(
        messages[4]["content"][1]["image_url"]["url"],
        "data:image/png;base64,AAAA"
    );
    assert_eq!(messages[5]["content"], "other thoughts. answer");
    assert_eq!(messages[5]["reasoning_content"], "");
    let rewritten = messages[5]["tool_calls"][0]["id"].as_str().unwrap();
    assert!(
        rewritten.len() <= 40 && !rewritten.contains(['|', '+', '/', '=']),
        "{rewritten}"
    );
    assert_eq!(
        messages[6],
        json!({ "role": "tool", "tool_call_id": rewritten, "content": "No result provided" })
    );
    assert_eq!(messages[8]["reasoning_content"], "");
    assert!(
        requests[0].body.get("tools").is_some_and(|t| t == &json!([])),
        "history with tool calls"
    );
    assert!(!requests[0].body.to_string().contains("call_err"));

    // Without image support the result says so and no user message is added.
    let blind = requests[1].body["messages"].as_array().unwrap();
    assert_eq!(
        blind[2]["content"],
        "(tool image omitted: model does not support images)"
    );
    assert_eq!(blind[4]["role"], "assistant");
}

#[tokio::test]
async fn reasoning_goes_back_in_the_field_it_came_in() {
    let server = Server::start(vec![
        Reply::sse(&[
            delta(json!({ "reasoning": "why" })),
            text("because"),
            finish("stop"),
            done(),
        ]),
        hello(),
    ])
    .await;
    let provider = provider_at(&server.url, presets::local_llm(&server.url));
    let model = model("local-llm", "m");
    let mut context = context("why?");
    let first = run_with(&provider, &model, &context).await.message;
    context.messages.push(Message::Assistant(first));
    context.messages.push(user("and?"));
    run_with(&provider, &model, &context).await;
    let replayed = &server.requests()[1].body["messages"][2];
    assert_eq!(
        replayed,
        &json!({ "role": "assistant", "content": "because", "reasoning": "why" })
    );
}

#[tokio::test]
async fn the_reply_budget_fits_the_context_and_extras_cannot_switch_models() {
    let server = Server::start(vec![hello(), hello()]).await;
    let provider = provider_at(&server.url, presets::local_llm(&server.url));
    let mut small = model("local-llm", "m");
    small.context_window = 16_000;
    small.max_output = 8_000;
    // About 8 000 tokens of input.
    let long = context(&"a".repeat(32_000));
    let options = StreamOptions {
        temperature: Some(0.2),
        extra: json!({ "top_p": 0.9, "model": "other", "messages": [], "stream": false }),
        ..StreamOptions::default()
    };
    collect(
        provider
            .stream(&small, &long, &options, CancellationToken::new())
            .await
            .unwrap(),
    )
    .await;
    // A nearly full context keeps a floor, so the server can report overflow.
    run_with(&provider, &small, &context(&"あ".repeat(20_000))).await;

    let requests = server.requests();
    let first = &requests[0].body;
    let budget = first["max_tokens"].as_u64().unwrap();
    assert!((3_800..=3_904).contains(&budget), "{budget}");
    assert_eq!(first["temperature"].to_string(), "0.2");
    assert_eq!(first["top_p"], 0.9);
    assert_eq!(first["model"], "m");
    assert_eq!(first["stream"], true);
    assert_eq!(first["messages"].as_array().unwrap().len(), 2);
    assert_eq!(requests[1].body["max_tokens"], 1024);
}

#[tokio::test]
async fn thinking_left_out_of_the_request_does_not_shrink_the_reply_budget() {
    let server = Server::start(vec![hello()]).await;
    let mut small = model("local-llm", "qwen");
    small.context_window = 16_000;
    small.max_output = 8_000;
    // 12 000 characters of thinking, of which 2 are sent.
    let context = Context {
        system_prompt: String::new(),
        messages: vec![
            user("start"),
            assistant(
                "local-llm",
                "qwen",
                StopReason::Stop,
                vec![
                    ContentBlock::Thinking {
                        text: format!("{}。結論", "考".repeat(12_000)),
                        signature: None,
                    },
                    ContentBlock::text("done"),
                ],
            ),
            user("next"),
        ],
        tools: Vec::new(),
    };
    let mut config = presets::local_llm(&server.url);
    config.compat.reasoning_replay = ReasoningReplay::ReasoningContent;
    config.compat.reasoning_replay_chars = Some(2);
    let provider = provider_at(&server.url, config);
    run_with(&provider, &small, &context).await;

    assert_eq!(server.requests()[0].body["max_tokens"], 8_000);
}

#[tokio::test]
async fn another_providers_model_and_a_missing_key_are_refused() {
    let server = Server::start(Vec::new()).await;
    let provider = provider_at(&server.url, presets::deepseek());
    let error = provider
        .stream(
            &model("opencode-go", "m"),
            &context("hi"),
            &StreamOptions::default(),
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("opencode-go"));

    let mut config = presets::deepseek();
    config.base_url = server.url.clone();
    let keyless = ChatProvider::new(config, ApiKey::resolver(|| Some("  ".into()))).unwrap();
    let error = keyless
        .stream(
            &model("deepseek", "m"),
            &context("hi"),
            &StreamOptions::default(),
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("API キー"));
    assert!(server.requests().is_empty());
    assert!(!format!("{:?}", ApiKey::fixed(KEY)).contains(KEY));
    assert!(!format!("{provider:?}").contains(KEY));
}

#[tokio::test]
async fn discovers_the_models_of_a_local_server() {
    let server = Server::start(vec![
        Reply::json(200, json!({ "data": [{ "id": "qwen3:8b", "context_length": 40960 }] })),
        Reply::json(401, json!({})),
        Reply::new(200, "text/html", vec![Step::Send(b"<html>".to_vec())]),
        Reply::json(200, json!({ "data": [] })),
    ])
    .await;
    let models = local::discover_models(&server.url, Some(KEY)).await.unwrap();
    assert_eq!(models[0].id, "qwen3:8b");
    assert_eq!(models[0].context_window, Some(40960));
    for expected in ["認証", "読めません", "モデルがありません"] {
        let error = local::discover_models(&server.url, None).await.unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
    let requests = server.requests();
    assert_eq!(
        (requests[0].method.as_str(), requests[0].path.as_str()),
        ("GET", "/v1/models")
    );
    assert_eq!(requests[0].headers["authorization"], format!("Bearer {KEY}"));
    assert!(!requests[1].headers.contains_key("authorization"));
}

#[tokio::test]
async fn earlier_reasoning_can_be_replayed_by_its_end() {
    let server = Server::start(vec![hello()]).await;
    let thinking = |text: &str| ContentBlock::Thinking {
        text: text.into(),
        signature: None,
    };
    let context = Context {
        system_prompt: String::new(),
        messages: vec![
            user("start"),
            assistant(
                "local-llm",
                "qwen",
                StopReason::ToolUse,
                vec![thinking("計画の前半。結論"), tool_call("call_1", json!({}))],
            ),
            tool_result("call_1", vec![ContentBlock::text("ok")]),
            assistant(
                "local-llm",
                "qwen",
                StopReason::Stop,
                vec![thinking("短い"), ContentBlock::text("done")],
            ),
            user("next"),
        ],
        tools: Vec::new(),
    };
    let mut config = presets::local_llm(&server.url);
    config.compat.reasoning_replay = ReasoningReplay::ReasoningContent;
    config.compat.reasoning_replay_chars = Some(2);
    let provider = provider_at(&server.url, config);
    run_with(&provider, &model("local-llm", "qwen"), &context).await;

    let requests = server.requests();
    let messages = requests[0].body["messages"].as_array().unwrap();
    assert_eq!(messages[1]["reasoning_content"], "結論");
    assert_eq!(messages[3]["reasoning_content"], "短い");
}

#[tokio::test]
async fn a_replay_budget_of_zero_sends_no_past_thinking() {
    let server = Server::start(vec![hello()]).await;
    let context = Context {
        system_prompt: String::new(),
        messages: vec![
            user("start"),
            assistant(
                "local-llm",
                "qwen",
                StopReason::Stop,
                vec![
                    ContentBlock::Thinking {
                        text: "計画。結論".into(),
                        signature: None,
                    },
                    ContentBlock::text("done"),
                ],
            ),
            user("next"),
        ],
        tools: Vec::new(),
    };
    let mut config = presets::local_llm(&server.url);
    config.compat.reasoning_replay = ReasoningReplay::ReasoningContent;
    config.compat.reasoning_replay_chars = Some(0);
    let provider = provider_at(&server.url, config);
    run_with(&provider, &model("local-llm", "qwen"), &context).await;

    let messages = server.requests()[0].body["messages"].as_array().unwrap().clone();
    assert_eq!(messages[1], json!({ "role": "assistant", "content": "done" }));
}

#[tokio::test]
async fn a_cut_reasoning_starts_at_a_sentence_and_a_repeat_is_left_out() {
    let server = Server::start(vec![hello()]).await;
    let thinking = |text: &str| ContentBlock::Thinking {
        text: text.into(),
        signature: None,
    };
    let step = |id: &str, text: &str| {
        assistant(
            "local-llm",
            "qwen",
            StopReason::ToolUse,
            vec![thinking(text), tool_call(id, json!({}))],
        )
    };
    let context = Context {
        system_prompt: String::new(),
        messages: vec![
            user("start"),
            step("call_1", "First the plan. Then read a.ts next."),
            tool_result("call_1", vec![ContentBlock::text("ok")]),
            step("call_2", "Then read a.ts next."),
            tool_result("call_2", vec![ContentBlock::text("ok")]),
            step("call_3", "長い計画を立てて考えた。次に b.ts を読む"),
            tool_result("call_3", vec![ContentBlock::text("ok")]),
            step("call_4", "word1 word2 word3 word4 word5"),
            tool_result("call_4", vec![ContentBlock::text("ok")]),
        ],
        tools: Vec::new(),
    };
    let mut config = presets::local_llm(&server.url);
    config.compat.reasoning_replay = ReasoningReplay::ReasoningContent;
    config.compat.reasoning_replay_chars = Some(22);
    let provider = provider_at(&server.url, config);
    run_with(&provider, &model("local-llm", "qwen"), &context).await;

    let requests = server.requests();
    let messages = requests[0].body["messages"].as_array().unwrap();
    // The last 22 characters begin at ". Then"; what is sent begins at "Then".
    assert_eq!(messages[1]["reasoning_content"], "Then read a.ts next.");
    // The same thought again is not sent a second time.
    assert!(messages[3].get("reasoning_content").is_none(), "{}", messages[3]);
    assert_eq!(messages[5]["reasoning_content"], "次に b.ts を読む");
    // With no sentence in the tail, it begins at a word.
    assert_eq!(messages[7]["reasoning_content"], "word3 word4 word5");
}

#[tokio::test]
async fn a_call_left_as_text_at_the_end_of_a_reply_is_read_as_a_call() {
    let markup =
        "<tool_call>\n<function=powerShell>\n<parameter=command>\ngit log\n</parameter>\n</function>\n</tool_call>";
    let server = Server::start(vec![
        Reply::sse(&[text("Checking.\n"), text(markup), finish("stop"), done()]),
        hello(),
    ])
    .await;
    let provider = provider_at(&server.url, presets::local_llm(&server.url));
    let qwen = model("local-llm", "qwen");
    let first = run(&provider, &qwen).await;

    assert_eq!(first.message.stop_reason, StopReason::ToolUse);
    let Some(ContentBlock::ToolCall { id, name, arguments }) = first.message.content.last() else {
        panic!("{:?}", first.message.content);
    };
    assert_eq!(
        (name.as_str(), arguments),
        ("powerShell", &json!({ "command": "git log" }))
    );

    // The next request sends it as a call, not as text.
    let context = Context {
        system_prompt: String::new(),
        messages: vec![
            user("go"),
            Message::Assistant(first.message.clone()),
            tool_result(id, vec![ContentBlock::text("Tool powerShell not found")]),
        ],
        tools: Vec::new(),
    };
    run_with(&provider, &qwen, &context).await;
    let requests = server.requests();
    let messages = requests[1].body["messages"].as_array().unwrap();
    assert_eq!(messages[1]["content"], "Checking.");
    assert_eq!(messages[1]["tool_calls"][0]["function"]["name"], "powerShell");
}
