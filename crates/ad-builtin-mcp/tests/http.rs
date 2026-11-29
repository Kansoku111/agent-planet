//! Servers over HTTP, reached the way an ordinary task reaches them: with ad-mcp.

mod common;

use std::sync::Arc;
use std::time::Duration;

use ad_builtin_mcp::{HttpGrant, ToolDef, ToolSet};
use ad_core::{CancellationToken, ContentBlock, ToolOutput};
use common::{App, call, config, connect, text};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

/// A server with a tool of each kind of answer, and one that waits to be cancelled.
fn sample(started: Arc<Notify>, cancelled: Arc<Notify>) -> Arc<ToolSet> {
    let schema = json!({ "type": "object", "properties": { "text": { "type": "string" } } });
    Arc::new(
        ToolSet::new("agent-desk-sample")
            .instructions("Use the sample tools.")
            .tool(
                ToolDef::new("echo", "Says the text back.", schema.clone()).read_only(),
                |arguments, _context| async move {
                    ToolOutput::text(arguments["text"].as_str().unwrap_or("nothing").to_string())
                },
            )
            .tool(
                ToolDef::new("picture", "A picture.", schema.clone()),
                |_arguments, _context| async {
                    ToolOutput {
                        content: vec![
                            ContentBlock::text("a dot"),
                            ContentBlock::Image {
                                media_type: "image/png".into(),
                                data: "aGVsbG8=".into(),
                            },
                        ],
                        is_error: false,
                        details: None,
                    }
                },
            )
            .tool(
                ToolDef::new("fail", "Fails.", schema.clone()),
                |_arguments, _context| async { ToolOutput::error("it broke") },
            )
            .tool(
                ToolDef::new("wait", "Waits until cancelled.", schema),
                move |_arguments, context| {
                    let (started, cancelled) = (started.clone(), cancelled.clone());
                    async move {
                        started.notify_one();
                        context.cancel.cancelled().await;
                        cancelled.notify_one();
                        ToolOutput::error("cancelled")
                    }
                },
            ),
    )
}

fn quiet() -> Arc<ToolSet> {
    sample(Arc::default(), Arc::default())
}

async fn soon(what: &str, notify: &Notify) {
    tokio::time::timeout(Duration::from_secs(20), notify.notified())
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen"));
}

#[tokio::test]
async fn a_client_lists_and_calls_the_tools_of_a_grant() {
    let app = App::start().await;
    let grant = app.host.grant(quiet()).unwrap();
    let server = connect(config(grant.spec("sample", &app.base())))
        .await
        .unwrap();

    let tools = server.tools();
    let mut names: Vec<(&str, bool)> = tools
        .iter()
        .map(|tool| (tool.public_name.as_str(), tool.read_only))
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            ("mcp__sample__echo", true),
            ("mcp__sample__fail", false),
            ("mcp__sample__picture", false),
            ("mcp__sample__wait", false),
        ]
    );
    let echo = tools.iter().find(|tool| tool.name == "echo").unwrap();
    assert_eq!(echo.description, "Says the text back.");
    assert_eq!(echo.input_schema["properties"]["text"]["type"], "string");
    let instructions = server.instructions().unwrap();
    assert!(
        instructions.contains("Use the sample tools."),
        "{instructions}"
    );

    let said = call(&server, "echo", json!({ "text": "こんにちは" }))
        .await
        .unwrap();
    assert_eq!(text(&said), "こんにちは");
    assert_ne!(said["isError"], true);
    // Arguments that are not an object arrive as an empty one.
    let bare = call(&server, "echo", Value::Null).await.unwrap();
    assert_eq!(text(&bare), "nothing");
    let picture = call(&server, "picture", json!({})).await.unwrap();
    assert_eq!(picture["content"][1]["type"], "image");
    assert_eq!(picture["content"][1]["mimeType"], "image/png");
    assert_eq!(picture["content"][1]["data"], "aGVsbG8=");
    let failed = call(&server, "fail", json!({})).await.unwrap();
    assert_eq!(failed["isError"], true);
    assert_eq!(text(&failed), "it broke");
    let unknown = call(&server, "nope", json!({})).await.unwrap_err();
    assert!(unknown.to_string().contains("nope"), "{unknown}");
    server.shutdown().await;
}

/// The status line of the answer to a raw request.
async fn status(port: u16, path: &str, headers: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let request = format!(
        "POST {path} HTTP/1.1\r\n{headers}Content-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = [0u8; 12];
    stream.read_exact(&mut answer).await.unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}

fn bearer(grant: &HttpGrant) -> String {
    format!("Authorization: Bearer {}\r\n", grant.token)
}

#[tokio::test]
async fn a_grant_needs_its_own_token_and_a_local_caller() {
    let app = App::start().await;
    let one = app.host.grant(quiet()).unwrap();
    let other = app.host.grant(quiet()).unwrap();
    assert_ne!(one.id, other.id);
    assert_ne!(one.token, other.token);
    assert!(!format!("{one:?}").contains(&one.token));
    assert!(!format!("{:?}", one.spec("a", &app.base())).contains(&one.token));

    // Another grant's token, and none at all.
    let borrowed = HttpGrant {
        id: one.id.clone(),
        token: other.token.clone(),
    };
    assert!(
        connect(config(borrowed.spec("a", &app.base())))
            .await
            .is_err()
    );
    let local = format!("Host: 127.0.0.1:{}\r\n", app.port);
    let path = one.path();
    assert_eq!(status(app.port, &path, &local).await, "HTTP/1.1 403");
    // A web page, even with the token.
    let page = format!(
        "{local}{}Origin: http://127.0.0.1:{}\r\n",
        bearer(&one),
        app.port
    );
    assert_eq!(status(app.port, &path, &page).await, "HTTP/1.1 403");
    // A name that only points here (DNS rebinding).
    let rebound = format!("Host: example.com\r\n{}", bearer(&one));
    assert_eq!(status(app.port, &path, &rebound).await, "HTTP/1.1 403");
    let missing = format!("{local}{}", bearer(&one));
    assert_eq!(
        status(app.port, "/mcp/unknown", &missing).await,
        "HTTP/1.1 403"
    );

    let server = connect(config(one.spec("a", &app.base()))).await.unwrap();
    assert!(app.host.revoke(&one.id));
    assert!(!app.host.revoke(&one.id));
    assert!(call(&server, "echo", json!({})).await.is_err());
    assert!(connect(config(one.spec("a", &app.base()))).await.is_err());
    // The other grant is not affected.
    let kept = connect(config(other.spec("b", &app.base()))).await.unwrap();
    assert_eq!(
        text(
            &call(&kept, "echo", json!({ "text": "still" }))
                .await
                .unwrap()
        ),
        "still"
    );
    server.shutdown().await;
    kept.shutdown().await;
}

#[tokio::test]
async fn a_cancelled_call_reaches_the_tool() {
    let app = App::start().await;
    let (started, cancelled) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let grant = app
        .host
        .grant(sample(started.clone(), cancelled.clone()))
        .unwrap();
    let server = connect(config(grant.spec("sample", &app.base())))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let running = {
        let (server, cancel) = (server.clone(), cancel.clone());
        tokio::spawn(async move { server.call_tool("wait", json!({}), &cancel).await })
    };
    soon("the call", &started).await;
    cancel.cancel();
    soon("the cancellation", &cancelled).await;
    assert!(running.await.unwrap().is_err());
    server.shutdown().await;
}

#[tokio::test]
async fn revoking_a_grant_cancels_its_running_calls() {
    let app = App::start().await;
    let (started, cancelled) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let grant = app
        .host
        .grant(sample(started.clone(), cancelled.clone()))
        .unwrap();
    let server = connect(config(grant.spec("sample", &app.base())))
        .await
        .unwrap();
    let running = {
        let server = server.clone();
        tokio::spawn(async move { call(&server, "wait", json!({})).await })
    };
    soon("the call", &started).await;
    app.host.revoke(&grant.id);
    soon("the cancellation", &cancelled).await;
    // The client is not left waiting for an answer that cannot come.
    let outcome = tokio::time::timeout(Duration::from_secs(20), running)
        .await
        .expect("the client still waits")
        .unwrap();
    assert!(
        outcome
            .as_ref()
            .map_or(true, |result| result["isError"] == true),
        "{outcome:?}"
    );
    server.shutdown().await;
}
