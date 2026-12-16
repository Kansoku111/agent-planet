mod support;

use std::time::{Duration, Instant};

use ad_core::*;
use ad_provider_openai::auth::StaticApiKey;
use ad_provider_openai::{ErrorKind, OpenAiProvider, Transport, error_info};
use futures::StreamExt;
use serde_json::{Value, json};
use support::*;

fn kind(message: &AssistantMessage) -> ErrorKind {
    error_info(message).expect("a failed message").kind
}

#[tokio::test]
async fn streams_reasoning_text_and_a_tool_call() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        sse(stream, &rich_answer()).await;
    })
    .await;
    let provider = api_provider(&server);
    let mut options = options("session-1");
    options.max_tokens = Some(4);
    options.temperature = Some(0.5);
    let events = run(&provider, &model("openai"), &context(), &options).await;
    let message = done(&events);

    assert_eq!(message.stop_reason, StopReason::ToolUse);
    assert_eq!(
        message.usage,
        Usage {
            input: 30,
            output: 40,
            cache_read: 60,
            cache_write: 10,
            reasoning: 25
        }
    );
    let [
        ContentBlock::Thinking {
            text: thinking,
            signature: Some(signature),
        },
        ContentBlock::Text { text },
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
        },
    ] = &message.content[..]
    else {
        panic!("unexpected content: {:?}", message.content);
    };
    assert_eq!(thinking, "Look first.\n\nThen read.");
    let item: Value = serde_json::from_str(signature).unwrap();
    assert_eq!(item["encrypted_content"], "ENCRYPTED");
    assert_eq!(text, "Reading the file.");
    assert_eq!((id.as_str(), name.as_str()), ("call_1", "read"));
    assert_eq!(*arguments, json!({ "path": "a.txt", "limit": 5 }));

    // The deltas add up to exactly the final blocks.
    let mut streamed = [String::new(), String::new(), String::new()];
    let mut tool_events = Vec::new();
    for event in &events {
        match event {
            StreamEvent::ThinkingDelta { index, delta } => streamed[*index].push_str(delta),
            StreamEvent::TextDelta { index, delta } => streamed[*index].push_str(delta),
            StreamEvent::ToolCallStart { index, id, name } => {
                tool_events.push(format!("start {index} {id} {name}"))
            }
            StreamEvent::ToolCallDelta { index, delta } => streamed[*index].push_str(delta),
            StreamEvent::ToolCallEnd { index } => tool_events.push(format!("end {index}")),
            _ => {}
        }
    }
    assert_eq!(
        streamed,
        ["Look first.\n\nThen read.", "Reading the file.", ARGUMENTS]
    );
    assert_eq!(tool_events, ["start 2 call_1 read", "end 2"]);

    let seen = server.seen();
    assert_eq!(seen[0].line, "POST /v1/responses");
    assert_eq!(seen[0].headers["authorization"], "Bearer test-api-key");
    assert_eq!(seen[0].headers["session_id"], "session-1");
    assert_eq!(seen[0].headers["x-client-request-id"], "session-1");
    let body = seen[0].json();
    assert_eq!(body["model"], "gpt-test");
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert_eq!(body["prompt_cache_key"], "session-1");
    assert_eq!(body["max_output_tokens"], 16);
    assert_eq!(body["temperature"], 0.5);
    assert_eq!(
        body["reasoning"],
        json!({ "effort": "high", "summary": "auto" })
    );
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(
        body["input"][0],
        json!({ "role": "developer", "content": "Be brief." })
    );
    assert_eq!(
        body["input"][1],
        json!({ "role": "user", "content": [{ "type": "input_text", "text": "hello" }] })
    );
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["strict"], false);
    assert!(body.get("fallbacks").is_none());
}

#[tokio::test]
async fn the_chatgpt_request_has_the_old_adjustments() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        sse(stream, &answer("ok")).await;
    })
    .await;
    let (provider, _) = codex(&server, Transport::Http);
    let mut model = model("openai-codex");
    model.reasoning = Some("max".into());
    let mut options = options(&"s".repeat(80));
    options.max_tokens = Some(1000);
    options.temperature = Some(1.0);
    options.extra = json!({ "reasoning_efforts": ["low", "medium", "high", "xhigh"], "allowedFallbackModels": ["other"], "fallbacks": ["other"] });
    done(&run(&provider, &model, &context(), &options).await);

    let seen = server.seen();
    let headers = &seen[0].headers;
    assert_eq!(headers["authorization"], "Bearer access-1");
    assert_eq!(headers["user-agent"], "Agent-Desk-SIWC/0.1");
    assert_eq!(headers["accept"], "text/event-stream");
    for absent in ["originator", "chatgpt-account-id", "openai-beta"] {
        assert!(!headers.contains_key(absent), "{absent}");
    }
    let body = seen[0].json();
    for absent in [
        "background",
        "conversation",
        "max_output_tokens",
        "max_tool_calls",
        "metadata",
        "moderation",
        "multi_agent",
        "prompt",
        "prompt_cache_retention",
        "safety_identifier",
        "temperature",
        "top_logprobs",
        "top_p",
        "truncation",
        "user",
        "previous_response_id",
        "service_tier",
        "fallbacks",
        "allowedFallbackModels",
    ] {
        assert!(body.get(absent).is_none(), "{absent}");
    }
    assert_eq!(body["prompt_cache_key"], "s".repeat(64));
    assert_eq!(body["reasoning"]["effort"], "xhigh");
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    let namespace = &body["tools"][0];
    assert_eq!(namespace["type"], "namespace");
    assert_eq!(namespace["name"], "agent_desk");
    assert_eq!(namespace["description"], "Agent Planet local tools");
    assert_eq!(namespace["tools"][0]["name"], "read");
    assert_eq!(namespace["tools"][0]["strict"], false);
}

fn history(first: AssistantMessage) -> Context {
    let mut context = context();
    context.messages.push(Message::Assistant(first));
    context
        .messages
        .push(Message::ToolResult(ToolResultMessage {
            archive: None,
            tool_call_id: "call_1".into(),
            tool_name: "read".into(),
            content: vec![
                ContentBlock::text("contents"),
                ContentBlock::Image {
                    media_type: "image/png".into(),
                    data: "QUJD".into(),
                },
            ],
            is_error: false,
            timestamp: 0,
        }));
    context.messages.push(Message::User(UserMessage {
        content: vec![
            ContentBlock::text("and this?"),
            ContentBlock::Image {
                media_type: "image/jpeg".into(),
                data: "REVG".into(),
            },
        ],
        timestamp: 0,
    }));
    context
}

#[tokio::test]
async fn replays_reasoning_ids_and_images_to_the_same_model_only() {
    let server = serve(|incoming, number| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        sse(
            stream,
            &if number == 0 {
                rich_answer()
            } else {
                answer("ok")
            },
        )
        .await;
    })
    .await;
    let (provider, _) = codex(&server, Transport::Http);
    let model_a = model("openai-codex");
    let first = done(&run(&provider, &model_a, &context(), &options("s")).await);
    // Saved and loaded like a session file.
    let first: AssistantMessage =
        serde_json::from_str(&serde_json::to_string(&first).unwrap()).unwrap();
    let context = history(first);
    done(&run(&provider, &model_a, &context, &options("s")).await);

    let body = server.seen()[1].json();
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 7, "{input:#?}");
    assert_eq!(input[2]["type"], "reasoning");
    assert_eq!(input[2]["encrypted_content"], "ENCRYPTED");
    assert_eq!(input[3]["id"], "msg_1");
    assert_eq!(input[3]["phase"], "final_answer");
    assert_eq!(input[3]["content"][0]["text"], "Reading the file.");
    assert_eq!(
        input[4],
        json!({ "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "namespace": "agent_desk", "arguments": ARGUMENTS })
    );
    assert_eq!(input[5]["type"], "function_call_output");
    assert_eq!(
        input[5]["output"][0],
        json!({ "type": "input_text", "text": "contents" })
    );
    assert_eq!(
        input[5]["output"][1]["image_url"],
        "data:image/png;base64,QUJD"
    );
    assert_eq!(
        input[6]["content"][1],
        json!({ "type": "input_image", "detail": "auto", "image_url": "data:image/jpeg;base64,REVG" })
    );

    // Another model gets the reasoning as text and no ids, and without image
    // support a note in place of each image.
    let mut model_b = model_a.clone();
    model_b.id = "gpt-other".into();
    model_b.supports_images = false;
    done(&run(&provider, &model_b, &context, &options("s")).await);
    let body = server.seen()[2].json();
    let input = body["input"].as_array().unwrap();
    assert!(
        input.iter().all(|item| item["type"] != "reasoning"),
        "{input:#?}"
    );
    assert_eq!(input[2]["content"][0]["text"], "Look first.\n\nThen read.");
    assert!(input[3].get("phase").is_none());
    assert_ne!(input[3]["id"], "msg_1");
    let call = &input[4];
    assert!(
        call.get("id").is_none() && call.get("namespace").is_none(),
        "{call}"
    );
    assert_eq!(
        input[5]["output"],
        "contents\n(tool image omitted: model does not support images)"
    );
    assert_eq!(
        input[6]["content"][1]["text"],
        "(image omitted: model does not support images)"
    );
    assert!(!body.to_string().contains("base64"));
}

#[tokio::test]
async fn a_saved_turn_without_state_still_replays_its_reasoning() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        sse(stream, &answer("ok")).await;
    })
    .await;
    let provider = api_provider(&server);
    let reasoning = r#"{"type":"reasoning","id":"rs_old","encrypted_content":"OLD","summary":[]}"#;
    // A reasoning item the service never stored and cannot be told about.
    let unusable = r#"{"type":"reasoning","id":"rs_bare","summary":[]}"#;
    let assistant = |signature: &str| {
        Message::Assistant(AssistantMessage {
            content: vec![
                ContentBlock::Thinking {
                    text: "t".into(),
                    signature: Some(signature.into()),
                },
                ContentBlock::text("answer"),
            ],
            provider: "openai".into(),
            model: "gpt-test".into(),
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error: None,
            provider_state: None,
            timestamp: 0,
        })
    };
    let mut context = context();
    context.messages = vec![
        user("a"),
        assistant(reasoning),
        user("b"),
        assistant(unusable),
        user("c"),
    ];
    done(&run(&provider, &model("openai"), &context, &options("s")).await);
    let body = server.seen()[0].json();
    let sent: Vec<&Value> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "reasoning")
        .collect();
    assert_eq!(sent.len(), 1, "{body}");
    assert_eq!(sent[0]["encrypted_content"], "OLD");
}

#[tokio::test]
async fn unfinished_turns_are_left_out_and_open_calls_get_a_placeholder() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        sse(stream, &answer("ok")).await;
    })
    .await;
    let provider = api_provider(&server);
    let assistant = |stop_reason, id: &str| {
        Message::Assistant(AssistantMessage {
            content: vec![ContentBlock::ToolCall {
                id: id.into(),
                name: "read".into(),
                arguments: json!({ "path": "x" }),
            }],
            provider: "anthropic".into(),
            model: "other".into(),
            usage: Usage::default(),
            stop_reason,
            error: None,
            provider_state: None,
            timestamp: 0,
        })
    };
    let result = |id: &str| {
        Message::ToolResult(ToolResultMessage {
            archive: None,
            tool_call_id: id.into(),
            tool_name: "read".into(),
            content: vec![],
            is_error: true,
            timestamp: 0,
        })
    };
    let mut context = context();
    context.messages = vec![
        user("a"),
        assistant(StopReason::Aborted, "toolu_aborted"),
        result("toolu_aborted"),
        assistant(StopReason::ToolUse, "toolu.open|fc_old"),
        user("b"),
        assistant(StopReason::ToolUse, "toolu_done"),
        result("toolu_done"),
    ];
    done(
        &run(
            &provider,
            &model("openai"),
            &context,
            &StreamOptions::default(),
        )
        .await,
    );
    let body = server.seen()[0].json();
    let summary: Vec<String> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let kind = item["type"].as_str().or(item["role"].as_str()).unwrap();
            format!("{kind} {}", item["call_id"].as_str().unwrap_or("-"))
        })
        .collect();
    assert_eq!(
        summary,
        [
            "developer -",
            "user -",
            "function_call toolu_open",
            "function_call_output toolu_open",
            "user -",
            "function_call toolu_done",
            "function_call_output toolu_done",
        ]
    );
    assert_eq!(body["input"][3]["output"], "No result provided");
    assert_eq!(body["input"][6]["output"], "(no tool output)");
    assert!(body["input"][2].get("id").is_none());
    assert!(body.get("prompt_cache_key").is_none());
}

#[tokio::test]
async fn cancelling_ends_the_stream_promptly_with_what_arrived() {
    let (closed_sender, mut closed) = tokio::sync::mpsc::unbounded_channel();
    let server = serve(move |incoming, _| {
        let closed_sender = closed_sender.clone();
        async move {
            let Incoming::Http(_, mut stream) = incoming else {
                return;
            };
            sse_start(&mut stream).await;
            sse_send(
                &mut stream,
                &[created(), message_added(0), text_delta(0, "part")],
            )
            .await;
            closed_by_client(stream).await;
            let _ = closed_sender.send(());
        }
    })
    .await;
    let provider = api_provider(&server);
    let cancel = CancellationToken::new();
    let mut stream = provider
        .stream(&model("openai"), &context(), &options("s"), cancel.clone())
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        let delta = matches!(event, StreamEvent::TextDelta { .. });
        events.push(event);
        if delta {
            break;
        }
    }
    let started = Instant::now();
    cancel.cancel();
    events.extend(stream.collect::<Vec<_>>().await);
    assert!(started.elapsed() < Duration::from_secs(2));
    let message = failed(&events);
    assert_eq!(message.stop_reason, StopReason::Aborted);
    assert_eq!(text_of(&message), "part");
    assert_eq!(kind(&message), ErrorKind::Aborted);
    tokio::time::timeout(Duration::from_secs(2), closed.recv())
        .await
        .expect("the request is dropped");
}

#[tokio::test]
async fn cancelling_during_a_retry_wait_aborts() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        reply(stream, 503, &[("retry-after", "30")], "{}").await;
    })
    .await;
    let provider = api_provider(&server);
    let cancel = CancellationToken::new();
    let stream = provider
        .stream(&model("openai"), &context(), &options("s"), cancel.clone())
        .await
        .unwrap();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    });
    let events = tokio::time::timeout(Duration::from_secs(5), stream.collect::<Vec<_>>())
        .await
        .unwrap();
    assert_eq!(failed(&events).stop_reason, StopReason::Aborted);
    assert_eq!(server.count("POST"), 1);
}

#[tokio::test]
async fn dropping_the_stream_drops_the_request() {
    let (closed_sender, mut closed) = tokio::sync::mpsc::unbounded_channel();
    let server = serve(move |incoming, _| {
        let closed_sender = closed_sender.clone();
        async move {
            let Incoming::Http(_, mut stream) = incoming else {
                return;
            };
            sse_start(&mut stream).await;
            sse_send(&mut stream, &[created()]).await;
            closed_by_client(stream).await;
            let _ = closed_sender.send(());
        }
    })
    .await;
    let provider = api_provider(&server).with_idle_timeout(Duration::from_secs(60));
    let stream = provider
        .stream(
            &model("openai"),
            &context(),
            &options("s"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(stream);
    tokio::time::timeout(Duration::from_secs(3), closed.recv())
        .await
        .expect("the request is dropped");
}

#[tokio::test]
async fn silence_times_out_before_and_after_the_headers() {
    let server = serve(|incoming, number| async move {
        let Incoming::Http(_, mut stream) = incoming else {
            return;
        };
        // First no response headers at all, then headers, one event without
        // content, and nothing more.
        if number > 0 {
            sse_start(&mut stream).await;
            sse_send(&mut stream, &[created()]).await;
        }
        hang(stream).await;
    })
    .await;
    let provider = api_provider(&server).with_idle_timeout(Duration::from_millis(900));
    for requests in 1..=2 {
        let message = failed(&run(&provider, &model("openai"), &context(), &options("s")).await);
        let info = error_info(&message).unwrap();
        assert_eq!((info.kind, info.retryable), (ErrorKind::Timeout, true));
        assert_eq!(server.count("POST"), requests);
    }
}

#[tokio::test]
async fn a_stall_after_content_ends_the_stream_without_resending() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, mut stream) = incoming else {
            return;
        };
        sse_start(&mut stream).await;
        sse_send(
            &mut stream,
            &[created(), message_added(0), text_delta(0, "half")],
        )
        .await;
        hang(stream).await;
    })
    .await;
    let provider = api_provider(&server).with_idle_timeout(Duration::from_millis(900));
    let message = failed(&run(&provider, &model("openai"), &context(), &options("s")).await);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        message.error.as_deref(),
        Some("OpenAI stream timed out: no data for 1 s")
    );
    let info = error_info(&message).unwrap();
    assert_eq!((info.kind, info.retryable), (ErrorKind::Timeout, true));
    assert_eq!(text_of(&message), "half");
    assert_eq!(server.count("POST"), 1);
}

#[tokio::test]
async fn a_refusal_that_says_when_to_come_back_is_sent_again() {
    let server = serve(|incoming, number| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        match number {
            0 => {
                reply(
                    stream,
                    429,
                    &[("retry-after-ms", "20")],
                    r#"{"error":{"message":"slow down","code":"rate_limit_exceeded"}}"#,
                )
                .await
            }
            1 => reply(stream, 503, &[("retry-after", "0")], "busy").await,
            _ => sse(stream, &answer("ok")).await,
        }
    })
    .await;
    let provider = api_provider(&server);
    let events = run(&provider, &model("openai"), &context(), &options("s")).await;
    let retries: Vec<u64> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::Retry { delay_ms } => Some(*delay_ms),
            _ => None,
        })
        .collect();
    // Both refusals before any output are reported, so the agent counts them as retries.
    assert_eq!(retries, [20, 0], "{events:?}");
    assert_eq!(text_of(&done(&events)), "ok");
    assert_eq!(server.count("POST"), 3);
    // Every attempt sends the same request.
    let bodies: Vec<String> = server.seen().into_iter().map(|s| s.body).collect();
    assert!(bodies.windows(2).all(|w| w[0] == w[1]));
}

#[tokio::test]
async fn other_transient_failures_are_left_to_the_caller() {
    let expected = [
        ErrorKind::Server,
        ErrorKind::RateLimit,
        ErrorKind::Transport,
        ErrorKind::EmptyResponse,
    ];
    for (case, expected) in expected.into_iter().enumerate() {
        let server = serve(move |incoming, _| async move {
            let Incoming::Http(_, stream) = incoming else {
                return;
            };
            match case {
                0 => reply(stream, 502, &[], "bad gateway").await,
                1 => {
                    let body = r#"{"error":{"message":"slow down","code":"rate_limit_exceeded"}}"#;
                    reply(stream, 429, &[], body).await
                }
                // Interrupted before anything was shown.
                2 => sse(stream, &[created()]).await,
                _ => sse(stream, &[created(), completed()]).await,
            }
        })
        .await;
        let provider = api_provider(&server);
        let message = failed(&run(&provider, &model("openai"), &context(), &options("s")).await);
        let info = error_info(&message).unwrap();
        assert_eq!(
            (info.kind, info.retryable),
            (expected, true),
            "{:?}",
            message.error
        );
        assert_eq!(server.count("POST"), 1, "{:?}", message.error);
    }
}

#[tokio::test]
async fn retries_run_out() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        reply(stream, 502, &[("retry-after-ms", "10")], "bad gateway").await;
    })
    .await;
    let provider = api_provider(&server);
    let message = failed(&run(&provider, &model("openai"), &context(), &options("s")).await);
    assert_eq!(kind(&message), ErrorKind::Server);
    assert_eq!(
        message.error.as_deref(),
        Some("OpenAI HTTP error 502: bad gateway")
    );
    assert_eq!(server.count("POST"), 3);

    // A caller that does all the retrying gets the first refusal.
    let provider = api_provider(&server).with_retry(ad_provider_openai::RetryPolicy::none());
    failed(&run(&provider, &model("openai"), &context(), &options("s")).await);
    assert_eq!(server.count("POST"), 4);
}

#[tokio::test]
async fn permanent_failures_are_classified_and_not_retried() {
    let cases: [(u16, &str, ErrorKind); 5] = [
        (
            400,
            r#"{"error":{"code":"context_length_exceeded","message":"Your input exceeds the context window of this model."}}"#,
            ErrorKind::ContextOverflow,
        ),
        (
            400,
            r#"{"error":{"type":"invalid_request_error","message":"Unknown parameter"}}"#,
            ErrorKind::InvalidRequest,
        ),
        (
            401,
            r#"{"error":{"code":"invalid_api_key","message":"Incorrect API key"}}"#,
            ErrorKind::Auth,
        ),
        (
            429,
            r#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#,
            ErrorKind::Quota,
        ),
        (
            429,
            r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"limit"}}"#,
            ErrorKind::Quota,
        ),
    ];
    for (status, body, expected) in cases {
        let server = serve(move |incoming, _| async move {
            let Incoming::Http(_, stream) = incoming else {
                return;
            };
            // Even with a wait named, these are not sent again.
            reply(stream, status, &[("retry-after-ms", "10")], body).await;
        })
        .await;
        let provider = api_provider(&server);
        let message = failed(&run(&provider, &model("openai"), &context(), &options("s")).await);
        assert_eq!(kind(&message), expected, "{body}: {:?}", message.error);
        assert_eq!(error_info(&message).unwrap().status, Some(status));
        assert_eq!(server.count("POST"), 1, "{body}");
        // The text alone says the same, for a reader without the details.
        let mut bare = message.clone();
        bare.provider_state = None;
        assert_eq!(kind(&bare), expected, "{:?}", message.error);
        if body.contains("subscription_sharing") {
            assert!(message.error.unwrap().contains("利用上限に達しました"));
        }
    }
}

#[tokio::test]
async fn a_long_retry_after_gives_up() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        reply(
            stream,
            429,
            &[("retry-after", "3600")],
            r#"{"error":{"message":"later"}}"#,
        )
        .await;
    })
    .await;
    let message = failed(
        &run(
            &api_provider(&server),
            &model("openai"),
            &context(),
            &options("s"),
        )
        .await,
    );
    assert_eq!(
        error_info(&message).unwrap().retry_after_ms,
        Some(3_600_000)
    );
    assert_eq!(server.count("POST"), 1);
}

#[tokio::test]
async fn errors_inside_the_stream_keep_their_status_and_code() {
    let cases = [
        (
            vec![
                created(),
                json!({ "type": "error", "status": 400, "error": { "code": "invalid_value", "message": "bad" } }),
            ],
            ErrorKind::InvalidRequest,
        ),
        (
            vec![
                json!({ "type": "response.failed", "response": { "status": "failed",
                "error": { "code": "context_length_exceeded", "message": "Your input exceeds the context window of this model." } } }),
            ],
            ErrorKind::ContextOverflow,
        ),
        (
            vec![
                json!({ "type": "response.failed", "response": { "status": "failed",
                "error": { "code": "subscription_sharing_usage_limit_exceeded", "message": "x" } } }),
            ],
            ErrorKind::Quota,
        ),
        (
            vec![json!({ "type": "error", "code": "server_error", "message": "try again" })],
            ErrorKind::Server,
        ),
    ];
    for (events, expected) in cases {
        let sent = events.clone();
        let server = serve(move |incoming, _| {
            let sent = sent.clone();
            async move {
                let Incoming::Http(_, stream) = incoming else {
                    return;
                };
                sse(stream, &sent).await;
            }
        })
        .await;
        let (provider, _) = codex(&server, Transport::Http);
        let message =
            failed(&run(&provider, &model("openai-codex"), &context(), &options("s")).await);
        assert_eq!(kind(&message), expected, "{:?}", message.error);
        assert_eq!(server.count("POST"), 1, "{:?}", message.error);
    }
}

#[tokio::test]
async fn an_incomplete_response_is_length_with_a_key_and_a_failure_on_chatgpt() {
    let incomplete = json!({ "type": "response.incomplete", "response": { "status": "incomplete",
        "incomplete_details": { "reason": "max_output_tokens" }, "usage": usage() } });
    let events = vec![
        created(),
        message_added(0),
        text_delta(0, "cut"),
        incomplete,
    ];
    let server = serve(move |incoming, _| {
        let events = events.clone();
        async move {
            let Incoming::Http(_, stream) = incoming else {
                return;
            };
            sse(stream, &events).await;
        }
    })
    .await;
    let message = done(
        &run(
            &api_provider(&server),
            &model("openai"),
            &context(),
            &options("s"),
        )
        .await,
    );
    assert_eq!(message.stop_reason, StopReason::Length);
    assert_eq!(message.usage.output, 40);

    let (provider, _) = codex(&server, Transport::Http);
    let message = failed(&run(&provider, &model("openai-codex"), &context(), &options("s")).await);
    assert_eq!(
        message.error.as_deref(),
        Some("SIWC stream did not complete (response.incomplete): max_output_tokens")
    );
}

#[tokio::test]
async fn a_tool_call_cut_by_the_output_limit_has_an_object_for_arguments() {
    let events = vec![
        created(),
        json!({ "type": "response.output_item.added", "output_index": 0,
            "item": { "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "arguments": "" } }),
        json!({ "type": "response.function_call_arguments.delta", "output_index": 0, "delta": "{\"path\": \"a" }),
        json!({ "type": "response.incomplete", "response": { "status": "incomplete",
            "incomplete_details": { "reason": "max_output_tokens" } } }),
    ];
    let server = serve(move |incoming, _| {
        let events = events.clone();
        async move {
            let Incoming::Http(_, stream) = incoming else {
                return;
            };
            sse(stream, &events).await;
        }
    })
    .await;
    let message = done(
        &run(
            &api_provider(&server),
            &model("openai"),
            &context(),
            &options("s"),
        )
        .await,
    );
    assert_eq!(message.stop_reason, StopReason::Length);
    let [ContentBlock::ToolCall { arguments, .. }] = &message.content[..] else {
        panic!("{:?}", message.content)
    };
    assert_eq!(*arguments, json!({}));
}

#[tokio::test]
async fn an_interrupted_stream_keeps_the_partial_tool_call_harmless() {
    let events: Vec<Value> = rich_answer()
        .into_iter()
        .take_while(|e| e["type"] != "response.function_call_arguments.done")
        .collect();
    let server = serve(move |incoming, _| {
        let events = events.clone();
        async move {
            let Incoming::Http(_, stream) = incoming else {
                return;
            };
            sse(stream, &events).await;
        }
    })
    .await;
    let (provider, _) = codex(&server, Transport::Http);
    let message = failed(&run(&provider, &model("openai-codex"), &context(), &options("s")).await);
    assert_eq!(
        message.error.as_deref(),
        Some("SIWC stream did not complete (interrupted)")
    );
    assert!(error_info(&message).unwrap().retryable);
    let Some(ContentBlock::ToolCall { arguments, .. }) = message.content.last() else {
        panic!()
    };
    assert_eq!(*arguments, json!({}));
    assert_eq!(server.count("POST"), 1);
}

#[tokio::test]
async fn argument_deltas_arrive_while_the_response_is_still_running() {
    // The caller's guard against runaway arguments depends on this.
    let (closed_sender, mut closed) = tokio::sync::mpsc::unbounded_channel();
    let server = serve(move |incoming, _| {
        let closed_sender = closed_sender.clone();
        async move {
            let Incoming::Http(_, mut stream) = incoming else {
                return;
            };
            sse_start(&mut stream).await;
            let added = json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "arguments": "" } });
            let padding = json!({ "type": "response.function_call_arguments.delta", "output_index": 0, "delta": " ".repeat(5000) });
            sse_send(&mut stream, &[created(), added, padding]).await;
            closed_by_client(stream).await;
            let _ = closed_sender.send(());
        }
    })
    .await;
    let provider = api_provider(&server);
    let cancel = CancellationToken::new();
    let mut stream = provider
        .stream(&model("openai"), &context(), &options("s"), cancel.clone())
        .await
        .unwrap();
    let delta = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(event) = stream.next().await {
            if let StreamEvent::ToolCallDelta { delta, .. } = event {
                return Some(delta);
            }
        }
        None
    })
    .await
    .expect("the delta arrives before the response ends");
    assert_eq!(delta, Some(" ".repeat(5000)));
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), closed.recv())
        .await
        .expect("the request is dropped");
}

#[tokio::test]
async fn a_model_of_another_provider_is_refused() {
    let server = serve(|_, _| async {}).await;
    let provider = api_provider(&server);
    let result = provider
        .stream(
            &model("openai-codex"),
            &context(),
            &options("s"),
            CancellationToken::new(),
        )
        .await;
    assert!(result.is_err());
    assert!(server.seen().is_empty());
}

#[tokio::test]
async fn a_missing_key_fails_without_a_request() {
    let server = serve(|_, _| async {}).await;
    let provider = OpenAiProvider::new(StaticApiKey::new(" "))
        .unwrap()
        .with_base_url(&server.base_url())
        .unwrap();
    let message = failed(&run(&provider, &model("openai"), &context(), &options("s")).await);
    assert_eq!(kind(&message), ErrorKind::Auth);
    assert!(server.seen().is_empty());
    assert!(
        OpenAiProvider::new(StaticApiKey::new("k"))
            .unwrap()
            .with_base_url("http://example.com/v1")
            .is_err()
    );
}

#[tokio::test]
async fn another_server_can_name_its_session_headers_and_add_its_own() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        sse(stream, &answer("ok")).await;
    })
    .await;
    let provider = api_provider(&server)
        .with_session_headers(&["X-Opencode-Session"])
        .unwrap()
        .with_header("x-extra", "1")
        .unwrap();
    done(
        &run(
            &provider,
            &model("openai"),
            &context(),
            &options("session-1"),
        )
        .await,
    );
    let headers = &server.seen()[0].headers;
    assert_eq!(headers["x-opencode-session"], "session-1");
    assert_eq!(headers["x-extra"], "1");
    assert_eq!(headers["authorization"], "Bearer test-api-key");
    assert!(!headers.contains_key("session_id"), "{headers:?}");
    assert!(!headers.contains_key("x-client-request-id"), "{headers:?}");

    // The credential cannot be replaced through either.
    assert!(
        api_provider(&server)
            .with_header("Authorization", "Bearer other")
            .is_err()
    );
    assert!(
        api_provider(&server)
            .with_session_headers(&["authorization"])
            .is_err()
    );
    assert!(api_provider(&server).with_header("a b", "1").is_err());
    let error = api_provider(&server)
        .with_header("x-extra", "private\nvalue")
        .err()
        .expect("a line break cannot be sent")
        .to_string();
    assert!(!error.contains("private"), "{error}");
}

#[tokio::test]
async fn a_redirect_is_not_followed_with_the_credential() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        reply(stream, 307, &[("location", "/elsewhere")], "").await;
    })
    .await;
    failed(
        &run(
            &api_provider(&server),
            &model("openai"),
            &context(),
            &options("s"),
        )
        .await,
    );
    assert!(server.seen().iter().all(|s| s.line == "POST /v1/responses"));
}
