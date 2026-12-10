//! One `agy acp` process: JSON-RPC 2.0, a message per line, over its stdin and stdout (the Agent
//! Client Protocol). What it asks or reports comes out of [`Conn::spawn`]'s receiver in order.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::headless::process::Process;
use crate::launch::{self, Env};

/// The end of what agy wrote to stderr, for an error message.
fn last_words(said: &str) -> String {
    let said = said.trim();
    let start = said.char_indices().rev().nth(799).map_or(0, |(at, _)| at);
    said[start..].to_string()
}

/// What a JSON-RPC error says: its message, and what `data` adds to it. agy's own reason (a
/// used quota, say) may be in either: which one it uses has not been seen on a real agy.
fn error_text(error: &Value) -> String {
    let Some(message) = error["message"].as_str() else {
        return error.to_string();
    };
    let data = match &error["data"] {
        Value::Null => return message.to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let data = data.trim();
    if data.is_empty() || message.contains(data) {
        return message.to_string();
    }
    format!("{message}: {}", ad_core::clip(data, 1000))
}

/// Something `agy acp` sent that was not an answer.
#[derive(Debug)]
pub enum Incoming {
    Notification {
        method: String,
        params: Value,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// The answer to a request. Comes in order with the rest, so that what agy reported
    /// before it is handled before the one who asked goes on; [`Conn::settle`] hands it over.
    Answer {
        id: u64,
        answer: Result<Value, String>,
    },
    /// Its output ended: the process is gone. What it wrote to stderr last. What still waits
    /// is failed with [`Conn::close_pending`].
    Closed(String),
}

type Waiting = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub struct Conn {
    input: mpsc::UnboundedSender<String>,
    pending: Waiting,
    /// What agy wrote to stderr last, once its output ended.
    ended: Arc<Mutex<Option<String>>>,
    next: AtomicU64,
    process: Arc<tokio::sync::Mutex<Process>>,
}

impl Conn {
    pub fn spawn(
        command: launch::Command,
        cwd: &Path,
        env: Env,
    ) -> anyhow::Result<(Arc<Conn>, mpsc::UnboundedReceiver<Incoming>)> {
        let mut process =
            Process::spawn(command, cwd, env).context("agy を起動できませんでした")?;
        let input = process.input.take().context("agy の入力がありません")?;
        let (_, empty) = mpsc::unbounded_channel();
        let mut output = std::mem::replace(&mut process.output, empty);
        let process = Arc::new(tokio::sync::Mutex::new(process));
        let pending: Waiting = Arc::default();
        let (incoming, receiver) = mpsc::unbounded_channel();
        let note: Arc<Mutex<Option<String>>> = Arc::default();
        let (waiting, ended, noted) = (pending.clone(), process.clone(), note.clone());
        tokio::spawn(async move {
            while let Some(line) = output.recv().await {
                let Ok(message) = serde_json::from_slice::<Value>(&line) else {
                    continue;
                };
                let method = message["method"].as_str().map(str::to_string);
                match (method, message.get("id").cloned()) {
                    (Some(method), Some(id)) if !id.is_null() => {
                        let params = message["params"].clone();
                        let _ = incoming.send(Incoming::Request { id, method, params });
                    }
                    (Some(method), _) => {
                        let params = message["params"].clone();
                        let _ = incoming.send(Incoming::Notification { method, params });
                    }
                    (None, Some(id)) => {
                        let Some(id) = id.as_u64() else { continue };
                        let answer = match message.get("error") {
                            Some(error) if !error.is_null() => Err(error_text(error)),
                            _ => Ok(message["result"].clone()),
                        };
                        let _ = incoming.send(Incoming::Answer { id, answer });
                    }
                    (None, None) => {}
                }
            }
            // The note first: what still waits fails with it.
            let said = ended.lock().await.stderr().await;
            *noted.lock().unwrap_or_else(PoisonError::into_inner) = Some(said.clone());
            if incoming.send(Incoming::Closed(said)).is_err() {
                // Nobody reads on: nobody would fail what waits either.
                waiting
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
            }
        });
        let conn = Conn {
            input,
            pending,
            ended: note,
            next: AtomicU64::new(1),
            process,
        };
        Ok((Arc::new(conn), receiver))
    }

    fn write(&self, message: Value) -> anyhow::Result<()> {
        self.input
            .send(format!("{message}\n"))
            .map_err(|_| anyhow!("agy が終了しています"))
    }

    /// Asks and waits for the answer; `None` waits as long as the process lives.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        limit: Option<Duration>,
    ) -> anyhow::Result<Value> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (answer, waited) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, answer);
        self.write(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        let answered = match limit {
            Some(limit) => match tokio::time::timeout(limit, waited).await {
                Ok(answered) => answered,
                Err(_) => {
                    self.pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&id);
                    bail!("agy が {method} に応答しません");
                }
            },
            None => waited.await,
        };
        match answered {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => bail!("{error}"),
            Err(_) => {
                let said = self
                    .ended
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                let said = last_words(said.as_deref().unwrap_or(""));
                if said.is_empty() {
                    bail!("agy が終了しました")
                }
                bail!("agy が終了しました: {said}")
            }
        }
    }

    /// Hands an answer to the request that waits for it.
    pub fn settle(&self, id: u64, answer: Result<Value, String>) {
        let waiter = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if let Some(waiter) = waiter {
            let _ = waiter.send(answer);
        }
    }

    /// Fails every request still waiting: agy is gone.
    pub fn close_pending(&self) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    pub fn notify(&self, method: &str, params: Value) -> anyhow::Result<()> {
        self.write(json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    pub fn answer(&self, id: &Value, result: Value) {
        let _ = self.write(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    pub fn refuse(&self, id: &Value, code: i64, message: &str) {
        let _ = self.write(json!({ "jsonrpc": "2.0", "id": id,
            "error": { "code": code, "message": message } }));
    }

    /// Ends the process and what it started.
    pub async fn kill(&self) {
        self.process.lock().await.kill_tree();
    }
}

#[cfg(test)]
mod tests {
    use super::error_text;
    use serde_json::json;

    #[test]
    fn an_error_says_its_message_and_its_data() {
        let plain = json!({ "code": -32603, "message": "You've reached your quota limit." });
        assert_eq!(error_text(&plain), "You've reached your quota limit.");
        let data = json!({ "code": -32603, "message": "Internal error",
            "data": { "details": "You have exhausted your quota on this model." } });
        assert!(error_text(&data).starts_with("Internal error: "));
        assert!(error_text(&data).contains("exhausted your quota"));
        let same = json!({ "message": "no such session", "data": "no such session" });
        assert_eq!(error_text(&same), "no such session");
        assert_eq!(error_text(&json!({ "code": 1 })), r#"{"code":1}"#);
    }
}
