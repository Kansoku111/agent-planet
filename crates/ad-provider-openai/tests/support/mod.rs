//! A fake Responses / sign-in server on 127.0.0.1 and small builders. Nothing
//! here ever talks to OpenAI, and every credential is made up.

#![allow(dead_code)]

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_core::*;
use ad_provider_openai::auth::{
    AuthEndpoints, ChatGptAuth, ChatGptCredential, MemoryCredentialStore,
};
use ad_provider_openai::{CodexProvider, OpenAiProvider, RetryPolicy, SocketTimings, Transport};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as Frame;

pub type Headers = HashMap<String, String>;
pub type Socket = WebSocketStream<TcpStream>;

pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Headers,
    pub body: String,
}

impl Request {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("request body is JSON")
    }
}

pub enum Incoming {
    Http(Request, TcpStream),
    /// A WebSocket handshake that is not answered yet.
    Upgrade(Headers, TcpStream),
}

/// What the server saw: "METHOD /path" or "UPGRADE /path", headers and body.
#[derive(Clone, Debug)]
pub struct Seen {
    pub line: String,
    pub headers: Headers,
    pub body: String,
}

impl Seen {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("recorded body is JSON")
    }
}

#[derive(Clone)]
pub struct Server {
    pub origin: String,
    pub seen: Arc<Mutex<Vec<Seen>>>,
}

impl Server {
    pub fn base_url(&self) -> String {
        format!("{}/v1", self.origin)
    }
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
    pub fn count(&self, prefix: &str) -> usize {
        self.seen()
            .iter()
            .filter(|s| s.line.starts_with(prefix))
            .count()
    }
}

fn parse_head(head: &str) -> (String, String, Headers) {
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let method = first.next().unwrap_or_default().to_owned();
    let path = first.next().unwrap_or_default().to_owned();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    (method, path, headers)
}

fn head_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
}

/// Starts a server; `handler` gets each connection with its number (from 0).
pub async fn serve<F, Fut>(handler: F) -> Server
where
    F: Fn(Incoming, usize) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = Server {
        origin: format!("http://{}", listener.local_addr().unwrap()),
        seen: Arc::default(),
    };
    let seen = server.seen.clone();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        let mut number = 0;
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let (seen, handler, index) = (seen.clone(), handler.clone(), number);
            number += 1;
            tokio::spawn(async move {
                // Peek first: a WebSocket handshake must stay unread.
                let mut buffer = vec![0u8; 16 * 1024];
                let head = loop {
                    let n = stream.peek(&mut buffer).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    if let Some(end) = head_end(&buffer[..n]) {
                        break String::from_utf8_lossy(&buffer[..end]).into_owned();
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                };
                let (method, path, headers) = parse_head(&head);
                if headers
                    .get("upgrade")
                    .is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
                {
                    seen.lock().unwrap().push(Seen {
                        line: format!("UPGRADE {path}"),
                        headers: headers.clone(),
                        body: String::new(),
                    });
                    handler(Incoming::Upgrade(headers, stream), index).await;
                    return;
                }
                let mut skip = vec![0u8; head.len()];
                if stream.read_exact(&mut skip).await.is_err() {
                    return;
                }
                let length = headers
                    .get("content-length")
                    .and_then(|l| l.parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; length];
                if stream.read_exact(&mut body).await.is_err() {
                    return;
                }
                let body = String::from_utf8_lossy(&body).into_owned();
                seen.lock().unwrap().push(Seen {
                    line: format!("{method} {path}"),
                    headers: headers.clone(),
                    body: body.clone(),
                });
                handler(
                    Incoming::Http(
                        Request {
                            method,
                            path,
                            headers,
                            body,
                        },
                        stream,
                    ),
                    index,
                )
                .await;
            });
        }
    });
    server
}

pub async fn reply(mut stream: TcpStream, status: u16, extra: &[(&str, &str)], body: &str) {
    let extra: String = extra.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    let response = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n{extra}\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

pub async fn reply_json(stream: TcpStream, body: Value) {
    reply(stream, 200, &[], &body.to_string()).await;
}

pub async fn sse_start(stream: &mut TcpStream) {
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    let _ = stream.write_all(head.as_bytes()).await;
}

pub async fn sse_send(stream: &mut TcpStream, events: &[Value]) {
    for event in events {
        let text = format!(
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap_or("message")
        );
        // Split writes, so events arrive in pieces.
        let bytes = text.as_bytes();
        let half = bytes.len() / 2;
        let _ = stream.write_all(&bytes[..half]).await;
        let _ = stream.flush().await;
        let _ = stream.write_all(&bytes[half..]).await;
    }
    let _ = stream.flush().await;
}

/// A whole successful or failed SSE response, then the end of the stream.
pub async fn sse(mut stream: TcpStream, events: &[Value]) {
    sse_start(&mut stream).await;
    sse_send(&mut stream, events).await;
    let _ = stream.shutdown().await;
}

/// Keeps a connection open without sending anything.
pub async fn hang<T>(_keep: T) {
    tokio::time::sleep(Duration::from_secs(600)).await;
}

/// Resolves when the client closes the connection.
pub async fn closed_by_client(mut stream: TcpStream) {
    let mut buffer = [0u8; 256];
    while matches!(stream.read(&mut buffer).await, Ok(n) if n > 0) {}
}

pub async fn accept(stream: TcpStream) -> Socket {
    tokio_tungstenite::accept_async(stream)
        .await
        .expect("websocket handshake")
}

/// The next request frame, or `None` once the client is gone.
pub async fn ws_recv(socket: &mut Socket) -> Option<Value> {
    loop {
        match socket.next().await? {
            Ok(Frame::Text(text)) => return serde_json::from_str(text.as_str()).ok(),
            Ok(Frame::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

pub async fn ws_send(socket: &mut Socket, events: &[Value]) {
    for event in events {
        let _ = socket.send(Frame::text(event.to_string())).await;
    }
}

// ---------------------------------------------------------------- events

pub fn created() -> Value {
    json!({ "type": "response.created", "response": { "id": "resp_1" } })
}

pub fn usage() -> Value {
    json!({
        "input_tokens": 100, "output_tokens": 40, "total_tokens": 140,
        "input_tokens_details": { "cached_tokens": 60, "cache_write_tokens": 10 },
        "output_tokens_details": { "reasoning_tokens": 25 }
    })
}

pub fn completed() -> Value {
    json!({ "type": "response.completed", "response": { "id": "resp_1", "status": "completed", "usage": usage() } })
}

pub fn text_delta(index: u64, delta: &str) -> Value {
    json!({ "type": "response.output_text.delta", "output_index": index, "delta": delta })
}

pub fn message_added(index: u64) -> Value {
    json!({ "type": "response.output_item.added", "output_index": index,
            "item": { "type": "message", "id": "msg_1", "role": "assistant", "content": [] } })
}

pub fn message_done(index: u64, text: &str) -> Value {
    json!({ "type": "response.output_item.done", "output_index": index,
            "item": { "type": "message", "id": "msg_1", "role": "assistant", "phase": "final_answer",
                      "content": [{ "type": "output_text", "text": text }] } })
}

/// A complete plain-text answer.
pub fn answer(text: &str) -> Vec<Value> {
    let half: String = text.chars().take(text.chars().count() / 2).collect();
    let rest = text[half.len()..].to_owned();
    vec![
        created(),
        message_added(0),
        text_delta(0, &half),
        text_delta(0, &rest),
        message_done(0, text),
        completed(),
    ]
}

pub const ARGUMENTS: &str = "{\"path\": \"a.txt\", \"limit\": 5}";

/// Reasoning with a summary, commentary text and a tool call whose arguments
/// arrive in pieces.
pub fn rich_answer() -> Vec<Value> {
    let mut events = vec![
        created(),
        json!({ "type": "response.output_item.added", "output_index": 0, "item": { "type": "reasoning", "id": "rs_1", "summary": [] } }),
        json!({ "type": "response.reasoning_summary_part.added", "output_index": 0 }),
        json!({ "type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "Look " }),
        json!({ "type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "first." }),
        json!({ "type": "response.reasoning_summary_part.done", "output_index": 0 }),
        json!({ "type": "response.reasoning_summary_part.added", "output_index": 0 }),
        json!({ "type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "Then read." }),
        json!({ "type": "response.output_item.done", "output_index": 0, "item": {
            "type": "reasoning", "id": "rs_1", "encrypted_content": "ENCRYPTED",
            "summary": [{ "type": "summary_text", "text": "Look first." }, { "type": "summary_text", "text": "Then read." }] } }),
        message_added(1),
        text_delta(1, "Reading "),
        text_delta(1, "the file."),
        message_done(1, "Reading the file."),
        json!({ "type": "response.output_item.added", "output_index": 2, "item": {
            "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "namespace": "agent_desk", "arguments": "" } }),
    ];
    let bytes: Vec<char> = ARGUMENTS.chars().collect();
    for chunk in bytes[..bytes.len() - 3].chunks(4) {
        events.push(json!({ "type": "response.function_call_arguments.delta", "output_index": 2, "delta": chunk.iter().collect::<String>() }));
    }
    // The last characters only arrive with the "done" event.
    events.push(json!({ "type": "response.function_call_arguments.done", "output_index": 2, "arguments": ARGUMENTS }));
    events.push(json!({ "type": "response.output_item.done", "output_index": 2, "item": {
        "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read", "namespace": "agent_desk", "arguments": ARGUMENTS } }));
    events.push(completed());
    events
}

// ---------------------------------------------------------------- requests

pub fn model(provider: &str) -> ModelRef {
    ModelRef {
        provider: provider.to_owned(),
        id: "gpt-test".to_owned(),
        reasoning: Some("high".to_owned()),
        context_window: 272_000,
        max_output: 32_000,
        supports_images: true,
    }
}

pub fn user(text: &str) -> Message {
    Message::User(UserMessage {
        content: vec![ContentBlock::text(text)],
        timestamp: 0,
    })
}

pub fn context() -> Context {
    Context {
        system_prompt: "Be brief.".to_owned(),
        messages: vec![user("hello")],
        tools: vec![ToolSpec {
            name: "read".to_owned(),
            description: "Read a file".to_owned(),
            parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
        }],
    }
}

pub fn options(session: &str) -> StreamOptions {
    StreamOptions {
        session_id: Some(session.to_owned()),
        ..Default::default()
    }
}

pub fn quick_retry(max_retries: u32) -> RetryPolicy {
    RetryPolicy {
        max_retries,
        initial_delay: Duration::from_millis(10),
        max_delay: Duration::from_millis(40),
        jitter: 0.0,
    }
}

pub fn api_provider(server: &Server) -> OpenAiProvider {
    OpenAiProvider::new(ad_provider_openai::auth::StaticApiKey::new("test-api-key"))
        .unwrap()
        .with_base_url(&server.base_url())
        .unwrap()
        .with_retry(quick_retry(3))
        .with_idle_timeout(Duration::from_secs(5))
}

pub fn credential(access: &str, signed_in_at: u64) -> ChatGptCredential {
    use base64::Engine as _;
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(json!({ "sub": "subject-1", "auth_time": signed_in_at }).to_string());
    ChatGptCredential {
        issuer: "https://auth.openai.com".into(),
        subject: "subject-1".into(),
        client_id: "client-1".into(),
        access_token: Some(access.into()),
        refresh_token: Some("test-refresh".into()),
        id_token: Some(format!("header.{claims}.signature")),
        expires_at: Some((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339()),
        scopes: vec!["openid".into(), "chatgpt.tokens.use.direct".into()],
        ..Default::default()
    }
}

pub fn timings() -> SocketTimings {
    SocketTimings {
        connect: Duration::from_secs(2),
        idle_close: Duration::from_secs(30),
        max_age: Duration::from_secs(60),
        cooldown: Duration::from_secs(60),
        // Generous, so a busy machine does not turn a socket answer into HTTP.
        first_event: Duration::from_secs(5),
    }
}

pub fn codex_with(
    server: &Server,
    store: Arc<MemoryCredentialStore>,
    transport: Transport,
) -> CodexProvider {
    let endpoints = AuthEndpoints::loopback(server.origin.clone()).unwrap();
    let auth = ChatGptAuth::with_endpoints(store, endpoints).unwrap();
    CodexProvider::new(auth)
        .unwrap()
        .with_loopback_base_url(&server.base_url())
        .unwrap()
        .with_socket_timings(timings())
        .with_transport(transport)
        .with_retry(quick_retry(3))
        .with_idle_timeout(Duration::from_secs(5))
}

pub fn codex(server: &Server, transport: Transport) -> (CodexProvider, Arc<MemoryCredentialStore>) {
    let store = Arc::new(MemoryCredentialStore::new(Some(credential("access-1", 1))));
    (codex_with(server, store.clone(), transport), store)
}

pub async fn run(
    provider: &dyn Provider,
    model: &ModelRef,
    context: &Context,
    options: &StreamOptions,
) -> Vec<StreamEvent> {
    let stream = provider
        .stream(model, context, options, CancellationToken::new())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), stream.collect())
        .await
        .expect("stream ends")
}

/// The final message, which must be the last event and the only final one.
pub fn finished(events: &[StreamEvent]) -> (bool, AssistantMessage) {
    let finals = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::Done { .. } | StreamEvent::Error { .. }))
        .count();
    assert_eq!(finals, 1, "exactly one final event: {events:?}");
    assert!(
        matches!(events.first(), Some(StreamEvent::Start)),
        "starts with Start: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, StreamEvent::Start))
            .count(),
        1
    );
    match events.last().unwrap() {
        StreamEvent::Done { message } => (true, message.clone()),
        StreamEvent::Error { message } => (false, message.clone()),
        other => panic!("last event is not final: {other:?}"),
    }
}

pub fn done(events: &[StreamEvent]) -> AssistantMessage {
    let (ok, message) = finished(events);
    assert!(ok, "expected success, got {:?}", message.error);
    message
}

pub fn failed(events: &[StreamEvent]) -> AssistantMessage {
    let (ok, message) = finished(events);
    assert!(!ok, "expected a failure, got {:?}", message.content);
    message
}

pub fn text_of(message: &AssistantMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}
