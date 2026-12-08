//! The connected windows, and the phones of remote access: events go to all of them (or only to
//! this PC's windows), replies and terminal data to one.
//!
//! Each client has a three-tier outbound queue:
//! 1. `ordered`: `hello`, RPC replies, and non-coalesced state events (`thread`, `team`,
//!    `sideChat`, `settings`, etc.) stay in strict FIFO order relative to each other so replies
//!    never overtake state transitions queued before them (e.g. `thread` before `thread.send`
//!    reply, which the UI outbox depends on).
//! 2. `terminal`: direct terminal output (`termData`, `termReset`, `termSize`) is kept separate so
//!    a noisy terminal cannot block RPC replies or status events, with a byte cap that drops the
//!    oldest `termData` chunks on a stalled link.
//! 3. `coalesced`: heavy full-snapshot updates (`turn`, `codexTurn`, `agyTurn`, `agentTurn`,
//!    `sideChatTurn`, `subagent`, `*Speed`) coalesce in place by key so a slow mobile link never
//!    accumulates a backlog of stale snapshots.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

/// Cap on queued terminal frames per client so noisy PTY output cannot exhaust memory or wedge a
/// slow phone link.
const MAX_TERMINAL_QUEUE_BYTES: usize = 512 * 1024;

struct TerminalEntry {
    droppable: bool,
    frame: String,
}

#[derive(Default)]
struct QueueState {
    /// `hello`, RPC replies, and lightweight state broadcasts in strict FIFO order.
    ordered: VecDeque<String>,
    /// Direct terminal output (`termData` / `termReset` / `termSize`), bounded in bytes.
    terminal: VecDeque<TerminalEntry>,
    terminal_bytes: usize,
    /// Full-snapshot broadcasts coalesced by key.
    coalesced: VecDeque<(String, String)>,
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

    fn push_ordered(&self, frame: String) {
        let mut queue = self.lock();
        if queue.closed {
            return;
        }
        queue.ordered.push_back(frame);
        drop(queue);
        self.notify.notify_one();
    }

    fn push_terminal(&self, frame: String, droppable: bool) {
        let mut queue = self.lock();
        if queue.closed {
            return;
        }
        let len = frame.len();
        queue.terminal.push_back(TerminalEntry { droppable, frame });
        queue.terminal_bytes += len;
        while queue.terminal_bytes > MAX_TERMINAL_QUEUE_BYTES && queue.terminal.len() > 1 {
            let Some(drop_at) = queue.terminal.iter().position(|entry| entry.droppable) else {
                break;
            };
            if let Some(removed) = queue.terminal.remove(drop_at) {
                queue.terminal_bytes = queue.terminal_bytes.saturating_sub(removed.frame.len());
            }
        }
        drop(queue);
        self.notify.notify_one();
    }

    fn push_coalesced(&self, key: &str, supersedes_speed: Option<&str>, frame: String) {
        let mut queue = self.lock();
        if queue.closed {
            return;
        }
        // A full turn snapshot already carries the latest outputSpeed; drop any older speed frame
        // for the same turn so it cannot arrive after a completed turn snapshot.
        if let Some(speed_key) = supersedes_speed {
            queue
                .coalesced
                .retain(|(slot_key, _)| slot_key != speed_key);
        }
        if let Some((_, existing)) = queue
            .coalesced
            .iter_mut()
            .rev()
            .find(|(slot_key, _)| slot_key == key)
        {
            *existing = frame;
            return;
        }
        queue.coalesced.push_back((key.to_string(), frame));
        drop(queue);
        self.notify.notify_one();
    }

    fn pop(&self) -> Pop {
        let mut queue = self.lock();
        if let Some(frame) = queue.ordered.pop_front() {
            return Pop::Frame(frame);
        }
        if let Some(entry) = queue.terminal.pop_front() {
            queue.terminal_bytes = queue.terminal_bytes.saturating_sub(entry.frame.len());
            return Pop::Frame(entry.frame);
        }
        if let Some((_, frame)) = queue.coalesced.pop_front() {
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
    /// Sends a direct frame (`hello`, RPC reply) in FIFO order with lightweight state events.
    /// Silently dropped once the connection is gone.
    pub fn send(&self, frame: &Value) {
        self.outbound.push_ordered(frame.to_string());
    }

    /// Sends a direct terminal frame (`termData`, `termReset`, `termSize`) on the bounded
    /// terminal queue so PTY output cannot block RPC replies or status updates.
    pub fn send_terminal(&self, frame: &Value) {
        let droppable = frame.get("event").and_then(Value::as_str) == Some("termData");
        self.outbound.push_terminal(frame.to_string(), droppable);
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

/// Key for full-snapshot events where a newer frame supersedes any unsent older one, plus an
/// optional matching `*Speed` key superseded by a full turn snapshot.
fn coalesce_keys(event: &str, fields: &Map<String, Value>) -> Option<(String, Option<String>)> {
    let field = |name: &str| fields.get(name).and_then(Value::as_str);
    let turn_id = || {
        fields
            .get("turn")
            .and_then(|turn| turn.get("id"))
            .and_then(Value::as_str)
    };
    match event {
        "turn" => {
            let (id, turn) = (field("threadId")?, turn_id()?);
            Some((
                format!("turn:{id}:{turn}"),
                Some(format!("turnSpeed:{id}:{turn}")),
            ))
        }
        "turnSpeed" => Some((
            format!("turnSpeed:{}:{}", field("threadId")?, field("turnId")?),
            None,
        )),
        "codexTurn" => {
            let (id, turn) = (field("taskId")?, turn_id()?);
            Some((
                format!("codexTurn:{id}:{turn}"),
                Some(format!("codexTurnSpeed:{id}:{turn}")),
            ))
        }
        "codexTurnSpeed" => Some((
            format!("codexTurnSpeed:{}:{}", field("taskId")?, field("turnId")?),
            None,
        )),
        "agyTurn" => Some((format!("agyTurn:{}:{}", field("taskId")?, turn_id()?), None)),
        "agentTurn" => {
            let (id, turn) = (field("id")?, turn_id()?);
            Some((
                format!("agentTurn:{id}:{turn}"),
                Some(format!("agentTurnSpeed:{id}:{turn}")),
            ))
        }
        "agentTurnSpeed" => Some((
            format!("agentTurnSpeed:{}:{}", field("id")?, field("turnId")?),
            None,
        )),
        "sideChatTurn" => Some((
            format!(
                "sideChatTurn:{}:{}:{}",
                field("kind")?,
                field("id")?,
                turn_id()?
            ),
            None,
        )),
        "subagent" => {
            let subagent_id = fields
                .get("subagent")
                .and_then(|sub| sub.get("id"))
                .and_then(Value::as_str)?;
            Some((
                format!("subagent:{}:{subagent_id}", field("threadId")?),
                None,
            ))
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
        let keys = coalesce_keys(event, &frame);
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
            if let Some((key, speed_key)) = &keys {
                client
                    .outbound
                    .push_coalesced(key, speed_key.as_deref(), text.clone());
            } else {
                client.outbound.push_ordered(text.clone());
            }
        }
    }

    /// Whether a window or phone would receive the detailed frames of task `id` (`turn`,
    /// `codexTurn`, `agyTurn`, `agentTurn`, `sideChatTurn`). A running turn is published many
    /// times a second and can be megabytes: its publishers ask first, so a turn nobody views is
    /// not copied and serialized only to be dropped by every client's watch.
    pub fn watched(&self, id: &str) -> bool {
        self.lock()
            .by_id
            .values()
            .any(|client| client.wants(Some(id)))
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
    fn status_events_keep_fifo_order_with_replies_while_turns_coalesce_behind() {
        let hub = Hub::default();
        let (client, mut queue) = hub.connect(true, || json!({ "event": "hello" }));
        assert_eq!(queue.try_recv().unwrap(), r#"{"event":"hello"}"#);

        hub.broadcast(
            "turnSpeed",
            json!({ "threadId": "t1", "turnId": "u1", "speed": { "tokensPerSecond": 10 } }),
        );
        hub.broadcast(
            "turn",
            json!({ "threadId": "t1", "turn": { "id": "u1", "text": "v1" } }),
        );
        hub.broadcast(
            "turn",
            json!({ "threadId": "t1", "turn": { "id": "u1", "text": "v2" } }),
        );
        // A state summary queued before an RPC reply must still arrive before that reply.
        hub.broadcast(
            "thread",
            json!({ "thread": { "id": "t1", "status": "running" } }),
        );
        client.send(&json!({ "id": 7, "ok": true, "result": null }));

        let first: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(first["event"], "thread");
        let second: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(second["id"], 7);
        // Only the latest snapshot of turn u1 remains; the superseded turnSpeed was dropped.
        let third: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(third["event"], "turn");
        assert_eq!(third["turn"]["text"], "v2");
        assert!(queue.try_recv().is_err());
    }

    #[test]
    fn terminal_output_does_not_block_replies_and_respects_byte_cap() {
        let hub = Hub::default();
        let (client, mut queue) = hub.connect(true, || json!({ "event": "hello" }));
        queue.try_recv().unwrap();

        let big = "x".repeat(200 * 1024);
        client.send_terminal(&json!({ "event": "termReset", "terminalId": "c1" }));
        for seq in 0..4 {
            client.send_terminal(
                &json!({ "event": "termData", "terminalId": "c1", "data": format!("{seq}:{big}") }),
            );
        }
        client.send(&json!({ "id": 9, "ok": true, "result": null }));

        // Reply goes ahead of terminal output.
        let reply: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(reply["id"], 9);
        // Control frame (termReset) is never dropped when capping termData.
        let reset: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(reset["event"], "termReset");
        let mut data_frames = Vec::new();
        while let Ok(raw) = queue.try_recv() {
            let frame: Value = serde_json::from_str(&raw).unwrap();
            data_frames.push(frame["data"].as_str().unwrap()[..2].to_string());
        }
        assert!(data_frames.len() < 4);
        assert_eq!(data_frames.last().map(String::as_str), Some("3:"));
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
        assert!(hub.watched("t1"));
        assert!(!hub.watched("t2"));

        let first: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(first["event"], "thread");
        let second: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(second["event"], "turn");
        assert_eq!(second["threadId"], "t1");
        assert!(queue.try_recv().is_err());
    }
}
