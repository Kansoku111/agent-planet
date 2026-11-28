mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ad_core::*;
use ad_provider_openai::auth::CredentialStore as _;
use ad_provider_openai::{CodexProvider, ErrorKind, SocketTimings, Transport, error_info};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use support::*;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

/// What the fake server saw on its sockets: the request frames in order, with
/// the number of the socket that got them, and sockets the client gave up.
struct Sockets {
    frames: mpsc::UnboundedReceiver<(usize, Value)>,
    closed: mpsc::UnboundedReceiver<usize>,
}

/// What to do with one request frame.
enum Act {
    Send(Vec<Value>),
    /// Send these, then keep the socket open and silent.
    Stall(Vec<Value>),
    /// Send these, then close with this code.
    Close(Vec<Value>, u16),
}

/// A server whose sockets answer request `n` (counted over all sockets) with
/// `script(socket, n)`. HTTP requests get a plain answer saying "over http".
async fn socket_server<F>(script: F) -> (Server, Sockets)
where
    F: Fn(usize, usize) -> Act + Send + Sync + 'static,
{
    let (frames_sender, frames) = mpsc::unbounded_channel();
    let (closed_sender, closed) = mpsc::unbounded_channel();
    let script = Arc::new(script);
    let requests = Arc::new(AtomicUsize::new(0));
    let sockets = Arc::new(AtomicUsize::new(0));
    let server = serve(move |incoming, _| {
        let (frames, closed) = (frames_sender.clone(), closed_sender.clone());
        let (script, requests, sockets) = (script.clone(), requests.clone(), sockets.clone());
        async move {
            match incoming {
                Incoming::Http(_, stream) => sse(stream, &answer("over http")).await,
                Incoming::Upgrade(_, stream) => {
                    let number = sockets.fetch_add(1, Ordering::SeqCst);
                    let mut socket = accept(stream).await;
                    while let Some(frame) = ws_recv(&mut socket).await {
                        let _ = frames.send((number, frame));
                        match script(number, requests.fetch_add(1, Ordering::SeqCst)) {
                            Act::Send(events) => ws_send(&mut socket, &events).await,
                            Act::Stall(events) => ws_send(&mut socket, &events).await,
                            Act::Close(events, code) => {
                                ws_send(&mut socket, &events).await;
                                let frame = CloseFrame {
                                    code: CloseCode::from(code),
                                    reason: "".into(),
                                };
                                let _ = socket.send(Frame::Close(Some(frame))).await;
                                while socket.next().await.is_some_and(|m| m.is_ok()) {}
                                break;
                            }
                        }
                    }
                    let _ = closed.send(number);
                }
            }
        }
    })
    .await;
    (server, Sockets { frames, closed })
}

fn ok() -> Act {
    Act::Send(answer("over socket"))
}

fn refusal(status: u16, code: &str) -> Act {
    Act::Send(vec![
        json!({ "type": "error", "status": status, "error": { "code": code, "message": "refused" },
        "headers": { "Retry-After-Ms": "10" } }),
    ])
}

async fn ask(provider: &CodexProvider, session: &str) -> Vec<StreamEvent> {
    run(
        provider,
        &model("openai-codex"),
        &context(),
        &options(session),
    )
    .await
}

async fn answer_of(provider: &CodexProvider, session: &str) -> (String, String) {
    let message = done(&ask(provider, session).await);
    let transport = message.provider_state.as_ref().unwrap()["transport"]
        .as_str()
        .unwrap()
        .to_owned();
    (text_of(&message), transport)
}

#[tokio::test]
async fn one_connection_serves_a_session() {
    let (server, mut sockets) = socket_server(|_, _| Act::Send(rich_answer())).await;
    let (provider, _) = codex(&server, Transport::Auto);
    let first = done(&ask(&provider, "a").await);
    assert_eq!(first.stop_reason, StopReason::ToolUse);
    assert_eq!(
        first.provider_state.as_ref().unwrap()["transport"],
        "websocket"
    );
    done(&ask(&provider, "a").await);
    assert_eq!(server.count("UPGRADE"), 1);
    assert_eq!(server.count("POST"), 0);

    let handshake = &server.seen()[0];
    assert_eq!(handshake.line, "UPGRADE /v1/responses");
    assert_eq!(handshake.headers["authorization"], "Bearer access-1");
    assert_eq!(handshake.headers["user-agent"], "Agent-Desk-SIWC/0.1");
    for absent in [
        "originator",
        "chatgpt-account-id",
        "openai-beta",
        "session_id",
    ] {
        assert!(!handshake.headers.contains_key(absent), "{absent}");
    }
    let (_, frame) = sockets.frames.recv().await.unwrap();
    assert_eq!(frame["type"], "response.create");
    assert!(frame.get("stream").is_none() && frame.get("previous_response_id").is_none());
    assert_eq!(frame["store"], false);
    assert_eq!(frame["prompt_cache_key"], "a");
    assert_eq!(frame["tools"][0]["type"], "namespace");

    // Each session has its own connection.
    done(&ask(&provider, "b").await);
    assert_eq!(server.count("UPGRADE"), 2);
}

#[tokio::test]
async fn a_request_without_a_session_uses_http() {
    let (server, _sockets) = socket_server(|_, _| ok()).await;
    let (provider, _) = codex(&server, Transport::Auto);
    let message = done(
        &run(
            &provider,
            &model("openai-codex"),
            &context(),
            &StreamOptions::default(),
        )
        .await,
    );
    assert_eq!(text_of(&message), "over http");
    assert_eq!(server.count("UPGRADE"), 0);
}

#[tokio::test]
async fn a_refreshed_token_keeps_the_connection_and_a_new_sign_in_replaces_it() {
    let (server, _sockets) = socket_server(|_, _| ok()).await;
    let (provider, store) = codex(&server, Transport::Auto);
    answer_of(&provider, "a").await;
    // A refresh: new access token, same sign-in time.
    store.save(&credential("access-2", 1)).await.unwrap();
    answer_of(&provider, "a").await;
    assert_eq!(server.count("UPGRADE"), 1);
    // Signing in again may pick another workspace.
    store.save(&credential("access-3", 2)).await.unwrap();
    answer_of(&provider, "a").await;
    assert_eq!(server.count("UPGRADE"), 2);
    assert_eq!(
        server.seen().last().unwrap().headers["authorization"],
        "Bearer access-3"
    );
}

#[tokio::test]
async fn a_kept_connection_refusing_after_a_refresh_is_replaced_once() {
    let (server, _sockets) = socket_server(|_, request| {
        if request == 1 {
            refusal(401, "token_expired")
        } else {
            ok()
        }
    })
    .await;
    let (provider, store) = codex(&server, Transport::Auto);
    answer_of(&provider, "a").await;
    store.save(&credential("access-2", 1)).await.unwrap();
    assert_eq!(
        answer_of(&provider, "a").await,
        ("over socket".into(), "websocket".into())
    );
    assert_eq!(server.count("UPGRADE"), 2);
    assert_eq!(
        server.seen().last().unwrap().headers["authorization"],
        "Bearer access-2"
    );
    assert_eq!(server.count("POST"), 0);
}

#[tokio::test]
async fn a_refused_request_reports_the_service_error() {
    let (server, _sockets) = socket_server(|_, request| match request {
        // Retried: a rate limit passes.
        0 => refusal(429, "rate_limit_exceeded"),
        1 => ok(),
        // Not retried.
        _ => refusal(429, "subscription_sharing_usage_limit_exceeded"),
    })
    .await;
    let (provider, _) = codex(&server, Transport::Auto);
    assert_eq!(answer_of(&provider, "a").await.1, "websocket");
    let message = failed(&ask(&provider, "a").await);
    let info = error_info(&message).unwrap();
    assert_eq!(
        (info.kind, info.status, info.retry_after_ms),
        (ErrorKind::Quota, Some(429), Some(10))
    );
    assert!(message.error.unwrap().contains("利用上限に達しました"));
    assert_eq!(server.count("POST"), 0);
}

#[tokio::test]
async fn a_400_and_the_connection_limit_fall_back_to_http() {
    for (status, code, sockets_after) in [
        (400, "unsupported_over_socket", 1),
        (429, "websocket_connection_limit_reached", 2),
    ] {
        let (server, _sockets) = socket_server(move |_, _| refusal(status, code)).await;
        let (provider, _) = codex(&server, Transport::Auto);
        assert_eq!(
            answer_of(&provider, "a").await,
            ("over http".into(), "http".into()),
            "{code}"
        );
        // Only the 400 starts a cooldown for new connections.
        answer_of(&provider, "a").await;
        assert_eq!(server.count("UPGRADE"), sockets_after, "{code}");
        assert_eq!(server.count("POST"), 2, "{code}");
    }
}

#[tokio::test]
async fn a_failed_handshake_falls_back_to_http_and_cools_down() {
    let server = serve(|incoming, _| async move {
        match incoming {
            Incoming::Upgrade(_, stream) => reply(stream, 503, &[], "{}").await,
            Incoming::Http(_, stream) => sse(stream, &answer("over http")).await,
        }
    })
    .await;
    let (provider, _) = codex(&server, Transport::Auto);
    assert_eq!(answer_of(&provider, "a").await.1, "http");
    assert_eq!(answer_of(&provider, "b").await.1, "http");
    assert_eq!(server.count("UPGRADE"), 1);
    assert_eq!(server.count("POST"), 2);
}

#[tokio::test]
async fn a_handshake_that_hangs_falls_back_to_http() {
    let server = serve(|incoming, _| async move {
        match incoming {
            Incoming::Upgrade(_, stream) => hang(stream).await,
            Incoming::Http(_, stream) => sse(stream, &answer("over http")).await,
        }
    })
    .await;
    let (provider, _) = codex(&server, Transport::Auto);
    let provider = provider.with_socket_timings(SocketTimings {
        connect: Duration::from_millis(300),
        ..timings()
    });
    assert_eq!(answer_of(&provider, "a").await.1, "http");
}

#[tokio::test]
async fn a_silent_socket_falls_back_to_http() {
    let (server, mut sockets) = socket_server(|_, request| {
        if request == 1 {
            Act::Stall(vec![])
        } else {
            ok()
        }
    })
    .await;
    let (provider, _) = codex(&server, Transport::Auto);
    let provider = provider.with_socket_timings(SocketTimings {
        first_event: Duration::from_millis(1500),
        ..timings()
    });
    assert_eq!(answer_of(&provider, "a").await.1, "websocket");
    // A reused socket going quiet is dropped without a cooldown.
    assert_eq!(answer_of(&provider, "a").await.1, "http");
    assert_eq!(sockets.closed.recv().await, Some(0));
    assert_eq!(answer_of(&provider, "a").await.1, "websocket");
    assert_eq!(server.count("UPGRADE"), 2);
}

#[tokio::test]
async fn a_socket_closed_before_answering_falls_back_to_http() {
    let (server, _sockets) = socket_server(|_, _| Act::Close(vec![], 1011)).await;
    let (provider, _) = codex(&server, Transport::Auto);
    assert_eq!(answer_of(&provider, "a").await.1, "http");
    // A new socket failing like that starts the cooldown.
    assert_eq!(answer_of(&provider, "b").await.1, "http");
    assert_eq!(server.count("UPGRADE"), 1);
}

#[tokio::test]
async fn a_request_too_big_for_the_socket_stays_on_http() {
    let (server, _sockets) = socket_server(|_, request| {
        if request == 0 {
            Act::Close(vec![], 1009)
        } else {
            ok()
        }
    })
    .await;
    let (provider, _) = codex(&server, Transport::Auto);
    assert_eq!(answer_of(&provider, "a").await.1, "http");
    // The same size is not tried again, while smaller requests are.
    assert_eq!(answer_of(&provider, "a").await.1, "http");
    assert_eq!(server.count("UPGRADE"), 1);
    let mut small = context();
    small.tools.clear();
    small.system_prompt.clear();
    let message = done(&run(&provider, &model("openai-codex"), &small, &options("a")).await);
    assert_eq!(text_of(&message), "over socket");
}

#[tokio::test]
async fn a_socket_closed_mid_answer_ends_the_stream_and_is_replaced() {
    let (server, _sockets) = socket_server(|_, request| match request {
        0 => Act::Close(
            vec![created(), message_added(0), text_delta(0, "half")],
            1000,
        ),
        // Closed after the first event but before any content: also the
        // caller's to retry.
        1 => Act::Close(vec![created()], 1000),
        _ => ok(),
    })
    .await;
    let (provider, _) = codex(&server, Transport::Auto);
    for text in ["half", ""] {
        let message = failed(&ask(&provider, "a").await);
        assert_eq!(
            message.error.as_deref(),
            Some("SIWC stream did not complete (interrupted)")
        );
        assert!(error_info(&message).unwrap().retryable);
        assert_eq!(text_of(&message), text);
    }
    assert_eq!(answer_of(&provider, "a").await.1, "websocket");
    assert_eq!(server.count("UPGRADE"), 3);
    assert_eq!(server.count("POST"), 0);
}

#[tokio::test]
async fn a_stalled_socket_times_out() {
    let (server, mut sockets) = socket_server(|_, request| match request {
        0 => Act::Stall(vec![created(), message_added(0), text_delta(0, "half")]),
        _ => ok(),
    })
    .await;
    let (provider, _) = codex(&server, Transport::Auto);
    let provider = provider.with_idle_timeout(Duration::from_millis(900));
    let message = failed(&ask(&provider, "a").await);
    assert_eq!(
        message.error.as_deref(),
        Some("SIWC stream timed out: no data for 1 s")
    );
    assert_eq!(error_info(&message).unwrap().kind, ErrorKind::Timeout);
    assert_eq!(sockets.closed.recv().await, Some(0));
    assert_eq!(answer_of(&provider, "a").await.1, "websocket");
}

#[tokio::test]
async fn an_error_event_mid_answer_drops_the_connection() {
    let (server, _sockets) = socket_server(|_, request| match request {
        0 => Act::Send(vec![created(), json!({ "type": "error", "status": 500, "error": { "code": "server_error", "message": "x" } })]),
        _ => ok(),
    })
    .await;
    let (provider, _) = codex(&server, Transport::Auto);
    let info = error_info(&failed(&ask(&provider, "a").await)).unwrap();
    assert_eq!((info.kind, info.retryable), (ErrorKind::Server, true));
    assert_eq!(answer_of(&provider, "a").await.1, "websocket");
    assert_eq!(server.count("UPGRADE"), 2);
}

#[tokio::test]
async fn cancelling_drops_the_socket() {
    let (server, mut sockets) = socket_server(|_, request| match request {
        0 => Act::Stall(vec![created(), message_added(0), text_delta(0, "part")]),
        _ => ok(),
    })
    .await;
    let (provider, _) = codex(&server, Transport::Auto);
    let cancel = CancellationToken::new();
    let mut stream = provider
        .stream(
            &model("openai-codex"),
            &context(),
            &options("a"),
            cancel.clone(),
        )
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
    assert_eq!(failed(&events).stop_reason, StopReason::Aborted);
    assert_eq!(sockets.closed.recv().await, Some(0));
    assert_eq!(answer_of(&provider, "a").await.1, "websocket");
    assert_eq!(server.count("UPGRADE"), 2);
}

#[tokio::test]
async fn cancelling_while_connecting_frees_the_session() {
    let server = serve(|incoming, number| async move {
        match incoming {
            Incoming::Upgrade(_, stream) if number == 0 => hang(stream).await,
            Incoming::Upgrade(_, stream) => {
                let mut socket = accept(stream).await;
                while ws_recv(&mut socket).await.is_some() {
                    ws_send(&mut socket, &answer("over socket")).await;
                }
            }
            Incoming::Http(_, stream) => sse(stream, &answer("over http")).await,
        }
    })
    .await;
    let (provider, _) = codex(&server, Transport::Auto);
    let cancel = CancellationToken::new();
    let stream = provider
        .stream(
            &model("openai-codex"),
            &context(),
            &options("a"),
            cancel.clone(),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    cancel.cancel();
    assert_eq!(
        failed(&stream.collect::<Vec<_>>().await).stop_reason,
        StopReason::Aborted
    );
    assert_eq!(answer_of(&provider, "a").await.1, "websocket");
}

#[tokio::test]
async fn an_overlapping_request_of_a_session_uses_http() {
    let (server, mut sockets) = socket_server(|_, _| Act::Stall(vec![created()])).await;
    let (provider, _) = codex(&server, Transport::Auto);
    let cancel = CancellationToken::new();
    let busy = provider
        .stream(
            &model("openai-codex"),
            &context(),
            &options("a"),
            cancel.clone(),
        )
        .await
        .unwrap();
    sockets.frames.recv().await.unwrap();
    assert_eq!(answer_of(&provider, "a").await.1, "http");
    cancel.cancel();
    busy.collect::<Vec<_>>().await;
    assert_eq!(server.count("UPGRADE"), 1);
}

#[tokio::test]
async fn idle_and_old_connections_are_replaced() {
    for shorter in [
        SocketTimings {
            idle_close: Duration::from_millis(700),
            ..timings()
        },
        SocketTimings {
            max_age: Duration::from_millis(900),
            ..timings()
        },
    ] {
        let (server, mut sockets) = socket_server(|_, _| ok()).await;
        let (provider, _) = codex(&server, Transport::Auto);
        let provider = provider.with_socket_timings(shorter);
        answer_of(&provider, "a").await;
        answer_of(&provider, "a").await;
        assert_eq!(server.count("UPGRADE"), 1);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(answer_of(&provider, "a").await.1, "websocket");
        assert_eq!(server.count("UPGRADE"), 2);
        assert_eq!(sockets.closed.recv().await, Some(0));
    }
}

#[tokio::test]
async fn pings_are_answered_while_a_connection_is_idle() {
    let (pong_sender, mut pongs) = mpsc::unbounded_channel();
    let server = serve(move |incoming, _| {
        let pong_sender = pong_sender.clone();
        async move {
            let Incoming::Upgrade(_, stream) = incoming else {
                return;
            };
            let mut socket = accept(stream).await;
            ws_recv(&mut socket).await;
            ws_send(&mut socket, &answer("one")).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = socket.send(Frame::Ping(vec![7].into())).await;
            while let Some(Ok(message)) = socket.next().await {
                if matches!(message, Frame::Pong(_)) {
                    let _ = pong_sender.send(());
                }
            }
        }
    })
    .await;
    let (provider, _) = codex(&server, Transport::Auto);
    answer_of(&provider, "a").await;
    tokio::time::timeout(Duration::from_secs(3), pongs.recv())
        .await
        .expect("a pong")
        .unwrap();
}

#[tokio::test]
async fn closing_a_session_closes_its_socket() {
    let (server, mut sockets) = socket_server(|_, _| ok()).await;
    let (provider, _) = codex(&server, Transport::Auto);
    answer_of(&provider, "a").await;
    answer_of(&provider, "b").await;
    provider.close_session("a");
    assert_eq!(sockets.closed.recv().await, Some(0));
    provider.close_connections();
    assert_eq!(sockets.closed.recv().await, Some(1));
}
