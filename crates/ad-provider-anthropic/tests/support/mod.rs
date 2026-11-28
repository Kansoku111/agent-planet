//! A scripted HTTP server on 127.0.0.1 standing in for the Messages API.

#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

#[derive(Clone)]
pub struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    chunks: Vec<(Duration, Vec<u8>)>,
    /// Keep the connection open after the last chunk.
    hang: bool,
    /// Never send anything, not even a status line.
    silent: bool,
}

impl Reply {
    fn new(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Reply {
            status,
            headers: vec![("content-type".into(), content_type.into())],
            chunks: vec![(Duration::ZERO, body)],
            hang: false,
            silent: false,
        }
    }

    /// A 200 event stream; the connection closes after it.
    pub fn sse(events: &[String]) -> Self {
        Reply::new(200, "text/event-stream", events.concat().into_bytes())
    }

    /// An event stream that stays open after these events.
    pub fn sse_then_hang(events: &[String]) -> Self {
        Reply {
            hang: true,
            ..Reply::sse(events)
        }
    }

    pub fn silent() -> Self {
        Reply {
            silent: true,
            hang: true,
            ..Reply::sse(&[])
        }
    }

    pub fn json(status: u16, body: Value) -> Self {
        Reply::new(status, "application/json", body.to_string().into_bytes())
    }

    pub fn error(status: u16, kind: &str, message: &str) -> Self {
        Reply::json(
            status,
            json!({"type": "error", "error": {"type": kind, "message": message}}),
        )
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Sends the body in pieces of `size` bytes, each as its own network write.
    pub fn in_pieces(mut self, size: usize) -> Self {
        let body: Vec<u8> = self.chunks.iter().flat_map(|(_, c)| c.clone()).collect();
        self.chunks = body
            .chunks(size)
            .map(|piece| (Duration::from_millis(1), piece.to_vec()))
            .collect();
        self
    }

    /// Sends each event after a pause.
    pub fn paced(events: &[String], pause: Duration) -> Self {
        let mut reply = Reply::sse(&[]);
        reply.chunks = events.iter().map(|e| (pause, e.clone().into_bytes())).collect();
        reply
    }
}

#[derive(Clone, Debug)]
pub struct Recorded {
    pub request_line: String,
    pub headers: HashMap<String, String>,
    pub body: Value,
}

pub struct FakeServer {
    pub url: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
    /// Number of hanging connections the client has closed.
    closed: watch::Receiver<usize>,
    accept: tokio::task::JoinHandle<()>,
}

impl FakeServer {
    /// Answers the n-th request with the n-th reply.
    pub async fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
        let (closed_tx, closed) = watch::channel(0);
        let closed_tx = Arc::new(closed_tx);
        let recorded = requests.clone();
        let accept = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                connections.spawn(serve(socket, recorded.clone(), replies.clone(), closed_tx.clone()));
            }
        });
        FakeServer {
            url,
            requests,
            closed,
            accept,
        }
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    pub async fn wait_for_client_close(&mut self) {
        tokio::time::timeout(Duration::from_secs(5), self.closed.wait_for(|count| *count > 0))
            .await
            .expect("the client did not close the connection")
            .unwrap();
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        // Aborting the accept loop drops its JoinSet and so every connection.
        self.accept.abort();
    }
}

async fn serve(
    mut socket: TcpStream,
    requests: Arc<Mutex<Vec<Recorded>>>,
    replies: Arc<Mutex<VecDeque<Reply>>>,
    closed: Arc<watch::Sender<usize>>,
) {
    let Some(request) = read_request(&mut socket).await else {
        return;
    };
    requests.lock().unwrap().push(request);
    let reply = replies.lock().unwrap().pop_front();
    let reply = reply.unwrap_or_else(|| Reply::error(400, "invalid_request_error", "unscripted request"));
    socket.set_nodelay(true).ok();

    if !reply.silent {
        let mut head = format!("HTTP/1.1 {} Scripted\r\nconnection: close\r\n", reply.status);
        for (name, value) in &reply.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        if socket.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        for (pause, chunk) in &reply.chunks {
            if !pause.is_zero() {
                tokio::time::sleep(*pause).await;
            }
            if socket.write_all(chunk).await.is_err() || socket.flush().await.is_err() {
                break;
            }
        }
    }
    if reply.hang {
        let mut buffer = [0_u8; 64];
        while matches!(socket.read(&mut buffer).await, Ok(n) if n > 0) {}
        closed.send_modify(|count| *count += 1);
    } else {
        socket.shutdown().await.ok();
    }
}

async fn read_request(socket: &mut TcpStream) -> Option<Recorded> {
    let mut data = Vec::new();
    let mut buffer = [0_u8; 8192];
    let head_end = loop {
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break at;
        }
        let n = socket.read(&mut buffer).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buffer[..n]);
    };
    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?.to_string();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let length: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut body = data.split_off(head_end + 4);
    while body.len() < length {
        let n = socket.read(&mut buffer).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&buffer[..n]);
    }
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    Some(Recorded {
        request_line,
        headers,
        body,
    })
}

// ---------------------------------------------------------------- events

pub fn event(data: Value) -> String {
    format!("event: {}\ndata: {data}\n\n", data["type"].as_str().unwrap())
}

pub fn message_start() -> String {
    event(json!({"type": "message_start", "message": {
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-test", "content": [],
        "usage": {"input_tokens": 12, "output_tokens": 1, "cache_read_input_tokens": 300, "cache_creation_input_tokens": 40},
    }}))
}

pub fn block_start(index: u64, block: Value) -> String {
    event(json!({"type": "content_block_start", "index": index, "content_block": block}))
}

pub fn delta(index: u64, delta: Value) -> String {
    event(json!({"type": "content_block_delta", "index": index, "delta": delta}))
}

pub fn text_delta(index: u64, text: &str) -> String {
    delta(index, json!({"type": "text_delta", "text": text}))
}

pub fn json_delta(index: u64, piece: &str) -> String {
    delta(index, json!({"type": "input_json_delta", "partial_json": piece}))
}

pub fn block_stop(index: u64) -> String {
    event(json!({"type": "content_block_stop", "index": index}))
}

/// `message_delta` followed by `message_stop`.
pub fn ending(stop_reason: &str) -> String {
    let delta = event(json!({
        "type": "message_delta",
        "delta": {"stop_reason": stop_reason, "stop_sequence": null},
        "usage": {"output_tokens": 55, "output_tokens_details": {"thinking_tokens": 20}},
    }));
    delta + &event(json!({"type": "message_stop"}))
}

pub fn text_reply(text: &str) -> Vec<String> {
    vec![
        message_start(),
        block_start(0, json!({"type": "text", "text": ""})),
        text_delta(0, text),
        block_stop(0),
        ending("end_turn"),
    ]
}
