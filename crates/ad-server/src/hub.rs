//! The connected windows, and the phones of remote access: events go to all of them (or only to
//! this PC's windows), replies and terminal data to one.
//!
//! Each client has a two-tier outbound queue: direct replies (`hello`, RPC replies, terminal data)
//! are sent ahead of broadcasts, and repeated full-snapshot broadcasts for the same turn coalesce
//! in place so a slow mobile link cannot accumulate stale frames behind Head-of-Line blocking.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct QueueState {
    /// Direct frames (`hello`, RPC replies, terminal output): sent before broadcast events.
    high: VecDeque<String>,
    /// Broadcast events, with an optional coalescing key for full-snapshot updates.
    events: VecDeque<(Option<String>, String)>,
    closed: bool,
}

#[derive(Default)]
struct Outbound {
    state: Mutex<QueueState>,
    notify: Notify,
}

impl Outbound {
    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push_high(&self, frame: String) {
        let mut queue = self.lock();
        if queue.closed {
            return;
        }
        queue.high.push_back(frame);
        drop(queue);
        self.notify.notify_one();
    }

    fn push_event(&self, coalesce_key: Option<&str>, frame: String) {
        let mut queue = self.lock();
        if queue.closed {
            return;
        }
        if let Some(key) = coalesce_key {
            if let Some((_, existing)) = queue
                .events
                .iter_mut()
                .rev()
                .find(|(slot_key, _)| slot_key.as_deref() == Some(key))
            {
                *existing = frame;
                return;
            }
            queue.events.push_back((Some(key.to_string()), frame));
        } else {
            queue.events.push_back((None, frame));
        }
        drop(queue);
        self.notify.notify_one();
    }

    fn pop(&self) -> Pop {
        let mut queue = self.lock();
        if let Some(frame) = queue.high.pop_front() {
            return Pop::Frame(frame);
        }
        if let Some((_, frame)) = queue.events.pop_front() {
            return Pop::Frame(frame);
        }
        if queue.closed {
            Pop::Closed
        } else {
            Pop::Empty
        }
    }

    fn close(&self) {
        self.lock().closed = true;
        self.notify.notify_waiters();
    }
}

enum Pop {
    Frame(String),
    Empty,
    Closed,
}

/// Receiving end of one connection's outbound queue.
pub struct Receiver {
    outbound: Arc<Outbound>,
}

impl Receiver {
    pub async fn recv(&mut self) -> Option<String> {
        loop {
            let notified = self.outbound.notify.notified();
            match self.outbound.pop() {
                Pop::Frame(frame) => return Some(frame),
                Pop::Closed => return None,
                Pop::Empty => notified.await,
            }
        }
    }

    #[cfg(test)]
    pub fn try_recv(&mut self) -> Result<String, tokio::sync::mpsc::error::TryRecvError> {
        use tokio::sync::mpsc::error::TryRecvError;
        match self.outbound.pop() {
            Pop::Frame(frame) => Ok(frame),
            Pop::Empty => Err(TryRecvError::Empty),
            Pop::Closed => Err(TryRecvError::Disconnected),
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.outbound.close();
    }
}

/// One connection's sending side.
#[derive(Clone, Debug)]
pub struct Client {
    pub id: u64,
    /// A phone connected through remote access, not a window on this PC.
    pub remote: bool,
    outbound: Arc<Outbound>,
    /// Task IDs whose detailed turn/subagent frames this client wants. `None` keeps legacy
    /// behavior (receive every broadcast, used by older clients and tests).
    watch: Arc<Mutex<Option<HashSet<String>>>>,
    /// Cancelled to disconnect it (a new link, remote access off).
    pub kicked: CancellationToken,
}

impl std::fmt::Debug for Outbound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Outbound").finish_non_exhaustive()
    }
}

impl Client {
    /// Silently dropped once the connection is gone.
    pub fn send(&self, frame: &Value) {
        self.outbound.push_high(frame.to_string());
    }

    /// Limits heavy turn/subagent broadcasts to `ids`, or restores all broadcasts with `None`.
    pub fn set_watch(&self, ids: Option<HashSet<String>>) {
        *self.watch.lock().unwrap_or_else(PoisonError::into_inner) = ids;
    }

    fn wants(&self, target: Option<&str>) -> bool {
        let Some(target) = target else {
            return true;
        };
        let guard = self.watch.lock().unwrap_or_else(PoisonError::into_inner);
        match guard.as_ref() {
            None => true,
            Some(ids) => ids.contains(target),
        }
    }
}

/// Task ID for events that only matter to clients currently viewing that task.
fn watch_target<'a>(event: &str, fields: &'a Map<String, Value>) -> Option<&'a str> {
    match event {
        "turn" | "turnSpeed" | "subagent" => fields.get("threadId").and_then(Value::as_str),
        "codexTurn" | "codexTurnSpeed" | "agyTurn" => fields.get("taskId").and_then(Value::as_str),
        "agentTurn" | "agentTurnSpeed" | "sideChatTurn" => fields.get("id").and_then(Value::as_str),
        _ => None,
    }
}

/// Key for full-snapshot events where a newer frame supersedes any unsent older one.
fn coalesce_key(event: &str, fields: &Map<String, Value>) -> Option<String> {
    let field = |name: &str| fields.get(name).and_then(Value::as_str);
    let turn_id = || {
        fields
            .get("turn")
            .and_then(|turn| turn.get("id"))
            .and_then(Value::as_str)
    };
    match event {
        "turn" => Some(format!("turn:{}:{}", field("threadId")?, turn_id()?)),
        "turnSpeed" => Some(format!(
            "turnSpeed:{}:{}",
            field("threadId")?,
            field("turnId")?
        )),
        "codexTurn" => Some(format!("codexTurn:{}:{}", field("taskId")?, turn_id()?)),
        "codexTurnSpeed" => Some(format!(
            "codexTurnSpeed:{}:{}",
            field("taskId")?,
            field("turnId")?
        )),
        "agyTurn" => Some(format!("agyTurn:{}:{}", field("taskId")?, turn_id()?)),
        "agentTurn" => Some(format!("agentTurn:{}:{}", field("id")?, turn_id()?)),
        "agentTurnSpeed" => Some(format!(
            "agentTurnSpeed:{}:{}",
            field("id")?,
            field("turnId")?
        )),
        "sideChatTurn" => Some(format!(
            "sideChatTurn:{}:{}:{}",
            field("kind")?,
            field("id")?,
            turn_id()?
        )),
        "subagent" => {
            let subagent_id = fields
                .get("subagent")
                .and_then(|sub| sub.get("id"))
                .and_then(Value::as_str)?;
            Some(format!("subagent:{}:{subagent_id}", field("threadId")?))
        }
        _ => None,
    }
}

#[derive(Default)]
struct Clients {
    next: u64,
    by_id: HashMap<u64, Client>,
}

pub struct Hub {
    clients: Mutex<Clients>,
    /// The windows on this PC.
    count: watch::Sender<usize>,
    /// The phones. Read without the lock: a hello frame is built while it is held.
    phones: AtomicUsize,
}

impl Default for Hub {
    fn default() -> Self {
        Hub {
            clients: Mutex::default(),
            count: watch::Sender::new(0),
            phones: AtomicUsize::new(0),
        }
    }
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, Clients> {
        self.clients.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a connection. `hello` builds the first frame while broadcasts are held back, so no
    /// change can fall between that snapshot and the client's first event. It must not broadcast.
    pub fn connect(&self, remote: bool, hello: impl FnOnce() -> Value) -> (Client, Receiver) {
        let outbound = Arc::new(Outbound::default());
        let mut clients = self.lock();
        clients.next += 1;
        let client = Client {
            id: clients.next,
            remote,
            outbound: outbound.clone(),
            watch: Arc::new(Mutex::new(None)),
            kicked: CancellationToken::new(),
        };
        client.send(&hello());
        clients.by_id.insert(client.id, client.clone());
        self.counted(&clients);
        (client, Receiver { outbound })
    }

    fn counted(&self, clients: &Clients) {
        let phones = clients.by_id.values().filter(|c| c.remote).count();
        self.phones.store(phones, Ordering::SeqCst);
        self.count.send_replace(clients.by_id.len() - phones);
    }

    pub fn disconnect(&self, id: u64) {
        let mut clients = self.lock();
        if let Some(client) = clients.by_id.remove(&id) {
            client.outbound.close();
        }
        self.counted(&clients);
    }

    /// Disconnects every phone.
    pub fn kick_remote(&self) {
        for client in self.lock().by_id.values().filter(|c| c.remote) {
            client.kicked.cancel();
        }
    }

    /// Sends `{ event, ...fields }` to every window and phone. `fields` must be a JSON object,
    /// e.g. `broadcast("thread", json!({ "thread": summary }))` (names and fields:
    /// web/src/store.ts).
    pub fn broadcast(&self, event: &str, fields: Value) {
        self.send_to(event, fields, true);
    }

    /// As [`Self::broadcast`], but only to the windows on this PC.
    pub fn broadcast_local(&self, event: &str, fields: Value) {
        self.send_to(event, fields, false);
    }

    fn send_to(&self, event: &str, fields: Value, phones_too: bool) {
        let mut frame = match fields {
            Value::Object(fields) => fields,
            Value::Null => Map::new(),
            other => panic!("event fields must be an object: {other}"),
        };
        let target = watch_target(event, &frame).map(str::to_string);
        let key = coalesce_key(event, &frame);
        let clients = self.lock();
        let recipients: Vec<&Client> = clients
            .by_id
            .values()
            .filter(|client| (phones_too || !client.remote) && client.wants(target.as_deref()))
            .collect();
        if recipients.is_empty() {
            return;
        }
        frame.insert("event".into(), event.into());
        let text = Value::Object(frame).to_string();
        for client in recipients {
            client.outbound.push_event(key.as_deref(), text.clone());
        }
    }

    /// The windows on this PC.
    pub fn count(&self) -> usize {
        *self.count.borrow()
    }

    /// The phones.
    pub fn remote_count(&self) -> usize {
        self.phones.load(Ordering::SeqCst)
    }

    /// Follows the number of windows on this PC.
    pub fn watch_count(&self) -> watch::Receiver<usize> {
        self.count.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hello_comes_first_then_events() {
        let hub = Hub::default();
        let (client, mut queue) = hub.connect(false, || json!({ "event": "hello" }));
        hub.broadcast("settings", json!({ "settings": {} }));
        assert_eq!(queue.try_recv().unwrap(), r#"{"event":"hello"}"#);
        let event: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(event, json!({ "event": "settings", "settings": {} }));
        assert_eq!(hub.count(), 1);
        hub.disconnect(client.id);
        assert_eq!(hub.count(), 0);
    }

    #[test]
    fn phones_are_counted_apart_and_get_only_shared_events() {
        let hub = Hub::default();
        let (window, mut local) = hub.connect(false, || json!({ "event": "hello" }));
        let (phone, mut remote) = hub.connect(true, || json!({ "event": "hello" }));
        assert_eq!((hub.count(), hub.remote_count()), (1, 1));
        hub.broadcast_local("codexLogin", json!({}));
        hub.broadcast("settings", json!({}));
        assert_eq!(local.try_recv().unwrap(), r#"{"event":"hello"}"#);
        assert_eq!(local.try_recv().unwrap(), r#"{"event":"codexLogin"}"#);
        remote.try_recv().unwrap();
        assert_eq!(remote.try_recv().unwrap(), r#"{"event":"settings"}"#);
        hub.kick_remote();
        assert!(phone.kicked.is_cancelled() && !window.kicked.is_cancelled());
        hub.disconnect(phone.id);
        assert_eq!((hub.count(), hub.remote_count()), (1, 0));
    }

    #[test]
    fn replies_jump_ahead_and_stale_turn_snapshots_coalesce() {
        let hub = Hub::default();
        let (client, mut queue) = hub.connect(true, || json!({ "event": "hello" }));
        assert_eq!(queue.try_recv().unwrap(), r#"{"event":"hello"}"#);

        hub.broadcast(
            "turn",
            json!({ "threadId": "t1", "turn": { "id": "u1", "text": "v1" } }),
        );
        hub.broadcast(
            "turn",
            json!({ "threadId": "t1", "turn": { "id": "u1", "text": "v2" } }),
        );
        hub.broadcast(
            "turn",
            json!({ "threadId": "t1", "turn": { "id": "u1", "text": "v3" } }),
        );
        client.send(&json!({ "id": 7, "ok": true, "result": null }));

        // Direct RPC reply arrives before queued broadcast turns.
        let first: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(first["id"], 7);
        // Only the latest snapshot of turn u1 remains in the queue.
        let second: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(second["event"], "turn");
        assert_eq!(second["turn"]["text"], "v3");
        assert!(queue.try_recv().is_err());
    }

    #[test]
    fn watch_filters_turn_broadcasts_but_keeps_summaries() {
        let hub = Hub::default();
        let (client, mut queue) = hub.connect(true, || json!({ "event": "hello" }));
        queue.try_recv().unwrap();

        client.set_watch(Some(HashSet::from(["t1".to_string()])));
        hub.broadcast("turn", json!({ "threadId": "t2", "turn": { "id": "u1" } }));
        hub.broadcast(
            "codexTurn",
            json!({ "taskId": "c2", "turn": { "id": "u1" } }),
        );
        hub.broadcast("agyTurn", json!({ "taskId": "a2", "turn": { "id": "u1" } }));
        hub.broadcast("agentTurn", json!({ "id": "g2", "turn": { "id": "u1" } }));
        hub.broadcast("thread", json!({ "thread": { "id": "t2" } }));
        hub.broadcast("turn", json!({ "threadId": "t1", "turn": { "id": "u2" } }));

        let first: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(first["event"], "thread");
        let second: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(second["event"], "turn");
        assert_eq!(second["threadId"], "t1");
        assert!(queue.try_recv().is_err());
    }
}
