//! A scripted HTTP server on 127.0.0.1 and helpers to read a provider stream.
//! No test talks to a real model API.

// Each test file uses its own part of these helpers.
#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, ModelRef, Provider, StreamEvent,
    StreamOptions, UserMessage,
};
use ad_provider_chat::{ApiKey, ChatConfig, ChatProvider};
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

pub const KEY: &str = "test-key-0123456789";
const LIMIT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub enum Step {
    Send(Vec<u8>),
    Sleep(u64),
    /// Keep the connection open and silent until the client closes it.
    Hang,
}

#[derive(Clone)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub steps: Vec<Step>,
}

impl Reply {
    pub fn new(status: u16, content_type: &str, steps: Vec<Step>) -> Self {
        Reply {
            status,
            headers: vec![("content-type".into(), content_type.into())],
            steps,
        }
    }

    /// A 200 event stream sent in one piece, after which the connection closes.
    pub fn sse(events: &[String]) -> Self {
        Reply::steps(vec![Step::Send(events.concat().into_bytes())])
    }

    pub fn steps(steps: Vec<Step>) -> Self {
        Reply::new(200, "text/event-stream", steps)
    }

    pub fn json(status: u16, body: Value) -> Self {
        Reply::new(
            status,
            "application/json",
            vec![Step::Send(body.to_string().into_bytes())],
        )
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

pub struct Server {
    pub url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    /// One message per hanging connection the client closed.
    closed: mpsc::UnboundedReceiver<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    /// Answers the n-th request with the n-th reply.
    pub async fn start(replies: Vec<Reply>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (closed_tx, closed) = mpsc::unbounded_channel();
        let log = seen.clone();
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (log, replies, closed_tx) = (log.clone(), replies.clone(), closed_tx.clone());
                tokio::spawn(async move { serve(socket, log, replies, closed_tx).await });
            }
        });
        Server {
            url,
            seen,
            closed,
            task,
        }
    }

    pub fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    pub async fn wait_for_close(&mut self) {
        tokio::time::timeout(LIMIT, self.closed.recv())
            .await
            .expect("the client did not close the connection")
            .unwrap();
    }
}

async fn serve(
    mut socket: TcpStream,
    log: Arc<Mutex<Vec<Seen>>>,
    replies: Arc<Mutex<VecDeque<Reply>>>,
    closed: mpsc::UnboundedSender<()>,
) {
    let Some(request) = read_request(&mut socket).await else {
        return;
    };
    log.lock().unwrap().push(request);
    let reply = replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| Reply::json(418, json!({ "error": { "message": "unexpected request" } })));
    let mut head = format!("HTTP/1.1 {} Scripted\r\nconnection: close\r\n", reply.status);
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    if socket.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    for step in reply.steps {
        match step {
            Step::Send(bytes) => {
                if socket.write_all(&bytes).await.is_err() || socket.flush().await.is_err() {
                    return;
                }
            }
            Step::Sleep(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
            Step::Hang => {
                let mut buffer = [0u8; 64];
                while matches!(socket.read(&mut buffer).await, Ok(n) if n > 0) {}
                let _ = closed.send(());
                return;
            }
        }
    }
    let _ = socket.shutdown().await;
}

async fn read_request(socket: &mut TcpStream) -> Option<Seen> {
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    let head_end = loop {
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let n = socket.read(&mut buffer).await.ok().filter(|n| *n > 0)?;
        data.extend_from_slice(&buffer[..n]);
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let (method, path) = (first.next()?.to_owned(), first.next()?.to_owned());
    let headers: BTreeMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let length: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = data[head_end + 4..].to_vec();
    while body.len() < length {
        let n = socket.read(&mut buffer).await.ok().filter(|n| *n > 0)?;
        body.extend_from_slice(&buffer[..n]);
    }
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    Some(Seen {
        method,
        path,
        headers,
        body,
    })
}

// ---------------------------------------------------------------- SSE text

pub fn data(value: Value) -> String {
    format!("data: {value}\n\n")
}

pub fn delta(delta: Value) -> String {
    data(json!({ "choices": [{ "index": 0, "delta": delta, "finish_reason": null }] }))
}

pub fn text(text: &str) -> String {
    delta(json!({ "content": text }))
}

pub fn finish(reason: &str) -> String {
    data(json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": reason }] }))
}

pub fn done() -> String {
    "data: [DONE]\n\n".into()
}

pub fn hello() -> Reply {
    Reply::sse(&[text("hello"), finish("stop"), done()])
}

// ---------------------------------------------------------------- provider

/// `config` pointed at the fake server, with delays short enough for tests.
pub fn provider_at(url: &str, mut config: ChatConfig) -> ChatProvider {
    config.base_url = url.to_owned();
    config.retry.initial_delay_ms = 5;
    config.retry.max_delay_ms = 20;
    ChatProvider::new(config, ApiKey::fixed(KEY)).unwrap()
}

pub fn model(provider: &str, id: &str) -> ModelRef {
    ModelRef {
        provider: provider.into(),
        id: id.into(),
        reasoning: None,
        context_window: 128_000,
        max_output: 4_000,
        supports_images: false,
    }
}

pub fn user(text: &str) -> Message {
    Message::User(UserMessage {
        content: vec![ContentBlock::text(text)],
        timestamp: 0,
    })
}

pub fn context(text: &str) -> Context {
    Context {
        system_prompt: "be brief".into(),
        messages: vec![user(text)],
        tools: Vec::new(),
    }
}

pub struct Run {
    pub events: Vec<StreamEvent>,
    pub message: AssistantMessage,
}

/// Reads a stream to its end and checks what every stream must satisfy: it
/// starts with `Start`, ends with exactly one `Done` or `Error`, and its deltas
/// add up to the final message.
pub async fn collect(mut stream: futures::stream::BoxStream<'static, StreamEvent>) -> Run {
    let mut events = Vec::new();
    while let Some(event) = tokio::time::timeout(LIMIT, stream.next())
        .await
        .expect("the stream hangs")
    {
        events.push(event);
    }
    check(events)
}

pub fn check(events: Vec<StreamEvent>) -> Run {
    assert!(matches!(events.first(), Some(StreamEvent::Start)), "{events:?}");
    let terminals = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::Done { .. } | StreamEvent::Error { .. }))
        .count();
    assert_eq!(terminals, 1, "{events:?}");
    let (message, succeeded) = match events.last() {
        Some(StreamEvent::Done { message }) => (message.clone(), true),
        Some(StreamEvent::Error { message }) => (message.clone(), false),
        other => panic!("the stream does not end with its result: {other:?}"),
    };
    let mut texts: BTreeMap<usize, String> = BTreeMap::new();
    let mut calls: BTreeMap<usize, (String, String, String, bool)> = BTreeMap::new();
    for event in &events {
        match event {
            StreamEvent::TextDelta { index, delta } | StreamEvent::ThinkingDelta { index, delta } => {
                texts.entry(*index).or_default().push_str(delta);
            }
            StreamEvent::ToolCallStart { index, id, name } => {
                assert!(!id.is_empty() && !name.is_empty());
                let old = calls.insert(*index, (id.clone(), name.clone(), String::new(), false));
                assert!(old.is_none(), "two calls start at index {index}");
            }
            StreamEvent::ToolCallDelta { index, delta } => {
                calls.get_mut(index).expect("delta before start").2.push_str(delta);
            }
            StreamEvent::ToolCallEnd { index } => {
                calls.get_mut(index).expect("end before start").3 = true;
            }
            _ => {}
        }
    }
    for (index, block) in message.content.iter().enumerate() {
        match block {
            ContentBlock::Text { text } | ContentBlock::Thinking { text, .. } => {
                assert_eq!(texts.get(&index), Some(text), "deltas of block {index}");
            }
            ContentBlock::ToolCall { id, name, arguments } => {
                let (start_id, start_name, streamed, ended) = &calls[&index];
                assert_eq!((start_id, start_name), (id, name));
                assert_eq!(*ended, succeeded, "ToolCallEnd marks a complete call");
                if let Ok(parsed) = serde_json::from_str::<Value>(streamed) {
                    assert_eq!(&parsed, arguments);
                }
            }
            ContentBlock::Image { .. } => panic!("no image in a reply"),
        }
    }
    Run { events, message }
}

pub async fn run_with(provider: &ChatProvider, model: &ModelRef, context: &Context) -> Run {
    let stream = provider
        .stream(model, context, &StreamOptions::default(), CancellationToken::new())
        .await
        .unwrap();
    collect(stream).await
}

pub async fn run(provider: &ChatProvider, model: &ModelRef) -> Run {
    run_with(provider, model, &context("hi")).await
}
