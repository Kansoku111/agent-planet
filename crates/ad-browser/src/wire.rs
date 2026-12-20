//! One read loop per connected task. Events can arrive before, between or after replies.
use crate::events::Events;
use anyhow::{Result, anyhow, bail, ensure};
use futures::{SinkExt, StreamExt, stream::SplitSink};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicU64, Ordering},
};
use tokio::{
    net::TcpStream,
    sync::{oneshot, watch},
    task::JoinHandle,
};
use tokio_tungstenite::{WebSocketStream, client_async, tungstenite::Message};

type Replies = HashMap<u64, (String, oneshot::Sender<Result<Value>>)>;
#[derive(Default)]
struct State {
    pending: Replies,
    pages: HashMap<String, Events>,
    closed: bool,
}

pub struct Wire {
    pub startup: Option<String>,
    pub url: String,
    state: Arc<Mutex<State>>,
    sink: tokio::sync::Mutex<SplitSink<WebSocketStream<TcpStream>, Message>>,
    next: AtomicU64,
    reader: JoinHandle<()>,
    pub changes: watch::Receiver<()>,
}
fn lock(s: &Mutex<State>) -> MutexGuard<'_, State> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}
impl State {
    fn receive(&mut self, mut msg: Value) -> bool {
        let session = msg["sessionId"].as_str().unwrap_or_default();
        if let Some(id) = msg["id"].as_u64() {
            if let Some((expected, tx)) = self.pending.remove(&id) {
                let result = if expected != session {
                    Err(anyhow!("Unexpected CDP session"))
                } else if let Some(err) = msg.get("error") {
                    Err(anyhow!(
                        "CDP: {}",
                        err["message"].as_str().unwrap_or("error")
                    ))
                } else {
                    Ok(msg["result"].take())
                };
                let _ = tx.send(result);
            }
            return false;
        }
        let method = msg["method"].as_str().unwrap_or_default();
        if method == "Target.detachedFromTarget" {
            if let Some(id) = msg["params"]["sessionId"].as_str() {
                self.pages.remove(id);
                self.pending.retain(|_, (s, _)| s != id);
            }
            return true;
        }
        if let Some(p) = self.pages.get_mut(session) {
            return p.event(method, &msg["params"]);
        }
        false
    }
}
struct Waiter<'a>(&'a Mutex<State>, u64);
impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        lock(self.0).pending.remove(&self.1);
    }
}
impl Drop for Wire {
    fn drop(&mut self) {
        self.reader.abort()
    }
}
impl Wire {
    pub async fn connect(port: u16, path: &str) -> Result<Self> {
        ensure!(
            path.strip_prefix("/devtools/browser/")
                .and_then(|s| uuid::Uuid::parse_str(s).ok())
                .is_some(),
            "Invalid DevTools endpoint"
        );
        let url = format!("ws://127.0.0.1:{port}{path}");
        let tcp = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await?;
        tcp.set_nodelay(true)?;
        let (ws, _) = client_async(&url, tcp).await?;
        let (sink, mut stream) = ws.split();
        let state = Arc::new(Mutex::new(State::default()));
        let inner = state.clone();
        let (notify, changes) = watch::channel(());
        let reader = tokio::spawn(async move {
            while let Some(Ok(msg)) = stream.next().await {
                match msg {
                    Message::Text(bytes) => {
                        let Ok(v) = serde_json::from_str(&bytes) else {
                            break;
                        };
                        if lock(&inner).receive(v) {
                            notify.send_replace(());
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            let mut s = lock(&inner);
            s.closed = true;
            s.pending.clear();
            s.pages.clear();
        });
        Ok(Self {
            startup: None,
            url,
            state,
            sink: tokio::sync::Mutex::new(sink),
            next: AtomicU64::new(1),
            reader,
            changes,
        })
    }
    pub fn closed(&self) -> bool {
        self.reader.is_finished() || lock(&self.state).closed
    }
    pub fn forget(&self, sid: &str) {
        lock(&self.state).pages.remove(sid);
    }
    pub fn register(&self, sid: &str) {
        lock(&self.state)
            .pages
            .insert(sid.into(), Events::default());
    }
    pub fn events<T>(&self, sid: &str, f: impl FnOnce(&mut Events) -> T) -> Result<T> {
        lock(&self.state)
            .pages
            .get_mut(sid)
            .map(f)
            .ok_or_else(|| anyhow!("The page is no longer attached. Refresh list_pages."))
    }
    pub async fn send(&self, sid: &str, method: &str, params: Value) -> Result<Value> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({"id":id,"method":method,"params":params});
        if !sid.is_empty() {
            msg["sessionId"] = json!(sid)
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut state = lock(&self.state);
            if state.closed {
                bail!("Browser disconnected")
            }
            state.pending.insert(id, (sid.into(), tx));
        }
        let _remove = Waiter(&self.state, id);
        self.sink
            .lock()
            .await
            .send(Message::Text(msg.to_string().into()))
            .await?;
        rx.await
            .map_err(|_| anyhow!("Browser disconnected. The operation was not replayed."))?
    }
    pub async fn root(&self, method: &str, params: Value) -> Result<Value> {
        self.send("", method, params).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        net::TcpListener,
        time::{Duration, timeout},
    };
    #[tokio::test]
    async fn event_interleaving_late_replies_and_lost_acknowledgements() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let fake = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let mut calls = Vec::new();
            while let Some(Ok(Message::Text(data))) = socket.next().await {
                let v: Value = serde_json::from_str(&data).unwrap();
                calls.push(v.clone());
                if calls.len() == 2 {
                    socket.send(json!({"method":"Page.frameNavigated","sessionId":"a","params":{"frame":{"id":"f"}}}).to_string().into()).await.unwrap();
                    for c in calls.iter().rev() {
                        socket.send(json!({"id":c["id"],"sessionId":c["sessionId"],"result":{"method":c["method"]}}).to_string().into()).await.unwrap();
                    }
                }
                if v["method"] == "click" {
                    break;
                }
            }
            calls
        });
        let wire = Wire::connect(port, &format!("/devtools/browser/{}", uuid::Uuid::new_v4()))
            .await
            .unwrap();
        wire.register("a");
        wire.register("b");
        let (a, b) = tokio::join!(
            wire.send("a", "one", json!({})),
            wire.send("b", "two", json!({}))
        );
        assert_eq!(a.unwrap()["method"], "one");
        assert_eq!(b.unwrap()["method"], "two");
        // This was the old document's UID. An event preceding a command reply
        // must invalidate it even if a subsequent snapshot has not yet been taken.
        let mut page = crate::page::Page::default();
        page.sid = "a".into();
        page.nodes.insert("old".into(), 42);
        let tab = crate::page::Tab {
            wire: &wire,
            page: &mut page,
        };
        assert!(tab.node("old").is_err());
        assert_eq!(wire.events("a", |e| e.epoch).unwrap(), 1);
        assert_eq!(wire.events("b", |e| e.epoch).unwrap(), 0);
        assert!(
            timeout(Duration::from_millis(45), wire.root("slow", json!({})))
                .await
                .is_err()
        );
        assert!(lock(&wire.state).pending.is_empty());
        for _ in 0..100 {
            wire.register("temp");
            wire.forget("temp");
            assert_eq!(lock(&wire.state).pages.len(), 2);
        }
        assert!(wire.send("a", "click", json!({})).await.is_err());
        assert_eq!(fake.await.unwrap().len(), 4);
        assert!(wire.closed());
    }
}
