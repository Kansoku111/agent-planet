//! A web search against a fake Responses server: the request carries the
//! hosted `web_search` tool, and the digest and sources come back.

mod support;

use ad_core::CancellationToken;
use ad_provider_openai::{ErrorKind, Transport};
use serde_json::{Value, json};
use support::*;

fn catalog() -> Value {
    json!({ "models": [
        { "slug": "gpt-6.1-terra", "visibility": "list" },
        { "slug": "gpt-6-luna", "visibility": "list" },
        { "slug": "gpt-hidden", "visibility": "hide" },
    ] })
}

fn searched() -> Vec<Value> {
    vec![
        created(),
        json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "web_search_call", "id": "ws_1", "status": "in_progress" } }),
        json!({ "type": "response.web_search_call.searching", "output_index": 0, "item_id": "ws_1" }),
        json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "web_search_call", "id": "ws_1", "status": "completed",
                          "action": { "type": "search", "query": "rust 2027",
                                      "sources": [{ "type": "url", "url": "https://read.example/page" }] } } }),
        message_added(1),
        text_delta(
            1,
            "Rust 2027 is planned ([Blog](https://blog.example/r?utm_source=openai)).",
        ),
        json!({ "type": "response.output_item.done", "output_index": 1,
                "item": { "type": "message", "id": "msg_1", "role": "assistant",
                          "content": [{ "type": "output_text",
                                        "text": "Rust 2027 is planned ([Blog](https://blog.example/r?utm_source=openai)).",
                                        "annotations": [{ "type": "url_citation", "url": "https://blog.example/r?utm_source=openai", "title": "Blog" }] }] } }),
        completed(),
    ]
}

#[tokio::test]
async fn a_search_asks_luna_with_the_hosted_tool() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(request, stream) = incoming else {
            return;
        };
        match request.path.as_str() {
            "/v1/models" => reply_json(stream, catalog()).await,
            _ => sse(stream, &searched()).await,
        }
    })
    .await;
    // The kept socket is never used: a search goes over HTTP.
    let (provider, _) = codex(&server, Transport::Auto);
    let result = provider
        .web_search("rust 2027", &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(
        result.content.as_deref(),
        Some("Rust 2027 is planned ([Blog](https://blog.example/r)).")
    );
    let sources: Vec<_> = result
        .sources
        .iter()
        .map(|s| (s.url.as_str(), s.title.as_deref()))
        .collect();
    assert_eq!(
        sources,
        [
            ("https://blog.example/r", Some("Blog")),
            ("https://read.example/page", None)
        ]
    );

    let posts: Vec<_> = server
        .seen()
        .into_iter()
        .filter(|seen| seen.line == "POST /v1/responses")
        .collect();
    assert_eq!(posts.len(), 1);
    assert_eq!(server.count("UPGRADE"), 0);
    let body = posts[0].json();
    assert_eq!(body["model"], "gpt-6-luna");
    assert_eq!(body["tools"], json!([{ "type": "web_search" }]));
    assert_eq!(body["include"], json!(["web_search_call.action.sources"]));
    assert_eq!(body["store"], false);
    assert_eq!(body["reasoning"], json!({ "effort": "low" }));
    assert_eq!(
        body["input"][0]["content"][0],
        json!({ "type": "input_text", "text": "rust 2027" })
    );
    assert_eq!(posts[0].headers["authorization"], "Bearer access-1");
}

#[tokio::test]
async fn an_answer_from_memory_and_a_failed_response_are_errors() {
    let server = serve(|incoming, number| async move {
        let Incoming::Http(request, stream) = incoming else {
            return;
        };
        if request.path == "/v1/models" {
            return reply_json(stream, catalog()).await;
        }
        let events = match number {
            1 => answer("I remember it."),
            _ => vec![
                created(),
                json!({ "type": "response.failed", "response": { "id": "resp_1",
                        "error": { "code": "server_error", "message": "broken" } } }),
            ],
        };
        sse(stream, &events).await;
    })
    .await;
    let (provider, _) = codex(&server, Transport::Http);
    let cancel = CancellationToken::new();
    let error = provider.web_search("q", &cancel).await.unwrap_err();
    assert!(
        error
            .message
            .contains("did not search the web; it said: I remember it."),
        "{error}"
    );
    let error = provider.web_search("q", &cancel).await.unwrap_err();
    assert!(error.message.contains("broken"), "{error}");
}

#[tokio::test]
async fn cancelling_stops_a_search() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(request, stream) = incoming else {
            return;
        };
        if request.path == "/v1/models" {
            return reply_json(stream, catalog()).await;
        }
        hang(stream).await;
    })
    .await;
    let (provider, _) = codex(&server, Transport::Http);
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        stop.cancel();
    });
    let error = provider.web_search("q", &cancel).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Aborted);
}

#[tokio::test]
async fn without_a_listed_model_nothing_is_searched() {
    let server = serve(|incoming, _| async move {
        let Incoming::Http(_, stream) = incoming else {
            return;
        };
        reply_json(
            stream,
            json!({ "models": [{ "slug": "gpt-hidden", "visibility": "hide" }] }),
        )
        .await;
    })
    .await;
    let (provider, _) = codex(&server, Transport::Http);
    let error = provider
        .web_search("q", &CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.message.contains("no available search model"));
    assert_eq!(server.count("POST"), 0);
}
