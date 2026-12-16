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
//!    accumulates a backlog of stale snapshots. A phone takes them at most once per `PHONE_PACE`
//!    (`SAVER_PACE` with its data saver on): the server rebuilds a running turn every 60 ms and a
//!    long one is megabytes, which a fast mobile link otherwise took every time, on mobile data.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use std::time::Duration;

use serde_json::{Map, Value};
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Least time between two sendings of the snapshots a phone watches.
pub const PHONE_PACE: Duration = Duration::from_millis(500);
/// The same with the page's data saver on (a phone's choice in Settings → スマホ).
pub const SAVER_PACE: Duration = Duration::from_secs(2);
/// After a state event or a reply, snapshots go out unpaced for this long, so the snapshot that
/// shows what the event says (a turn ending, an approval to answer) follows it at once.
const PACE_GRACE: Duration = Duration::from_millis(200);

/// Cap on queued terminal frames per client so noisy PTY output cannot exhaust memory or wedge a
/// slow phone link.
const MAX_TERMINAL_QUEUE_BYTES: usize = 512 * 1024;

struct TerminalEntry {
    droppable: bool,
    frame: String,
}

struct Coalesced {
    key: String,
    frame: String,
    /// It shows a turn that has ended.
    settled: bool,
}

#[derive(Default)]
struct QueueState {
    /// `hello`, RPC replies, and lightweight state broadcasts in strict FIFO order.
    ordered: VecDeque<String>,
    /// Direct terminal output (`termData` / `termReset` / `termSize`), bounded in bytes.
    terminal: VecDeque<TerminalEntry>,
    terminal_bytes: usize,
    /// Full-snapshot broadcasts coalesced by key.
    coalesced: VecDeque<Coalesced>,
    /// Least time between bursts of `coalesced` frames; zero for the windows on this PC.
    pace: Duration,
    /// `coalesced` frames wait until then.
    paced_until: Option<Instant>,
    /// Pacing starts again only after then (`PACE_GRACE`).
    unpaced_until: Option<Instant>,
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
        if !queue.pace.is_zero() {
            queue.paced_until = None;
            queue.unpaced_until = Some(Instant::now() + PACE_GRACE);
        }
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

    /// `settled`: the snapshot of a turn that has ended, which goes out without waiting.
    fn push_coalesced(
        &self,
        key: &str,
        supersedes_speed: Option<&str>,
        frame: String,
        settled: bool,
    ) {
        let mut queue = self.lock();
        if queue.closed {
            return;
        }
        if settled {
            queue.paced_until = None;
        }
        // A full turn snapshot already carries the latest outputSpeed; drop any older speed frame
        // for the same turn so it cannot arrive after a completed turn snapshot.
        if let Some(speed_key) = supersedes_speed {
            queue.coalesced.retain(|slot| slot.key != speed_key);
        }
        if let Some(existing) = queue
            .coalesced
            .iter_mut()
            .rev()
            .find(|slot| slot.key == key)
        {
            existing.frame = frame;
            existing.settled = settled;
            if settled {
                drop(queue);
                self.notify.notify_one();
            }
            return;
        }
        queue.coalesced.push_back(Coalesced {
            key: key.to_string(),
            frame,
            settled,
        });
        drop(queue);
        self.notify.notify_one();
    }

    fn pop(&self) -> Pop {
        let mut queue = self.lock();
        if let Some(frame) = queue.ordered.pop_front() {
            return Pop::Frame(Outgoing::plain(frame));
        }
        if let Some(entry) = queue.terminal.pop_front() {
            queue.terminal_bytes = queue.terminal_bytes.saturating_sub(entry.frame.len());
            return Pop::Frame(Outgoing::plain(entry.frame));
        }
        if !queue.coalesced.is_empty() {
            let now = Instant::now();
            if let Some(until) = queue.paced_until
                && now < until
            {
                return Pop::Wait(until);
            }
            if let Some(slot) = queue.coalesced.pop_front() {
                let grace = queue.unpaced_until.is_some_and(|until| now < until);
                if queue.coalesced.is_empty() && !queue.pace.is_zero() && !grace {
                    queue.paced_until = Some(now + queue.pace);
                }
                return Pop::Frame(Outgoing {
                    frame: slot.frame,
                    snapshot: Some(Snapshot {
                        key: slot.key,
                        settled: slot.settled,
                    }),
                });
            }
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

/// A frame on its way out.
pub struct Outgoing {
    pub frame: String,
    /// Set for a coalesced snapshot: a newer frame under the same key replaces it.
    pub snapshot: Option<Snapshot>,
}

pub struct Snapshot {
    pub key: String,
    /// It shows a turn that has ended: no newer frame under its key is expected.
    pub settled: bool,
}

impl Outgoing {
    fn plain(frame: String) -> Self {
        Outgoing {
            frame,
            snapshot: None,
        }
    }
}

enum Pop {
    Frame(Outgoing),
    Empty,
    /// Only paced frames are queued; they may go at this time.
    Wait(Instant),
    Closed,
}

/// Receiving end of one connection's outbound queue.
pub struct Receiver {
    outbound: Arc<Outbound>,
}

impl Receiver {
    pub async fn recv(&mut self) -> Option<Outgoing> {
        loop {
            let notified = self.outbound.notify.notified();
            match self.outbound.pop() {
                Pop::Frame(frame) => return Some(frame),
                Pop::Closed => return None,
                Pop::Empty => notified.await,
                Pop::Wait(until) => {
                    tokio::select! {
                        () = notified => {}
                        () = tokio::time::sleep_until(until) => {}
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub fn try_recv(&mut self) -> Result<String, tokio::sync::mpsc::error::TryRecvError> {
        use tokio::sync::mpsc::error::TryRecvError;
        match self.outbound.pop() {
            Pop::Frame(outgoing) => Ok(outgoing.frame),
            Pop::Empty | Pop::Wait(_) => Err(TryRecvError::Empty),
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
    /// False while the page's subagent panel is closed: its `subagent` frames then come without
    /// their items (`itemsOmitted`), which can be hundreds of tool calls each, many a second.
    subagent_items: Arc<AtomicBool>,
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

    /// As [`Self::send`], for a frame already written out.
    pub fn send_text(&self, frame: String) {
        self.outbound.push_ordered(frame);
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

    /// Whether `subagent` frames carry their items (true until the page says otherwise).
    pub fn set_subagent_items(&self, wanted: bool) {
        self.subagent_items.store(wanted, Ordering::SeqCst);
    }

    /// The page's data saver: snapshots come at most once per `SAVER_PACE`.
    pub fn set_saver(&self, on: bool) {
        let pace = pace_for(self.remote, on);
        let mut queue = self.outbound.lock();
        queue.pace = pace;
        if pace.is_zero() {
            queue.paced_until = None;
        }
        drop(queue);
        self.outbound.notify.notify_one();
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

fn pace_for(remote: bool, saver: bool) -> Duration {
    if saver {
        SAVER_PACE
    } else if remote {
        PHONE_PACE
    } else {
        Duration::ZERO
    }
}

/// Whether a snapshot shows a turn that has ended: it goes out without waiting for the pace.
fn settled(event: &str, fields: &Map<String, Value>) -> bool {
    matches!(
        event,
        "turn" | "codexTurn" | "agyTurn" | "agentTurn" | "sideChatTurn"
    ) && fields
        .get("turn")
        .and_then(|turn| turn.get("status"))
        .and_then(Value::as_str)
        .is_some_and(|status| status != "running")
}

/// A `subagent` frame without the subagent's items, for pages whose panel is closed.
fn without_items(frame: &Map<String, Value>) -> Option<String> {
    let mut frame = frame.clone();
    let subagent = frame.get_mut("subagent")?.as_object_mut()?;
    subagent.insert("items".into(), Value::Array(Vec::new()));
    subagent.insert("itemsOmitted".into(), Value::Bool(true));
    Some(Value::Object(frame).to_string())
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
        outbound.lock().pace = pace_for(remote, false);
        let mut clients = self.lock();
        clients.next += 1;
        let client = Client {
            id: clients.next,
            remote,
            outbound: outbound.clone(),
            watch: Arc::new(Mutex::new(None)),
            subagent_items: Arc::new(AtomicBool::new(true)),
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
        let settled = settled(event, &frame);
        let lean = (event == "subagent"
            && recipients
                .iter()
                .any(|client| !client.subagent_items.load(Ordering::SeqCst)))
        .then(|| without_items(&frame))
        .flatten();
        let text = Value::Object(frame).to_string();
        for client in recipients {
            if let Some((key, speed_key)) = &keys {
                let text = match &lean {
                    Some(lean) if !client.subagent_items.load(Ordering::SeqCst) => lean,
                    _ => &text,
                };
                client
                    .outbound
                    .push_coalesced(key, speed_key.as_deref(), text.clone(), settled);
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

    fn text_of(raw: Result<String, tokio::sync::mpsc::error::TryRecvError>) -> Value {
        let frame: Value = serde_json::from_str(&raw.expect("a frame")).unwrap();
        frame["turn"]["text"].clone()
    }

    #[test]
    fn a_phone_gets_running_turns_paced_but_endings_and_events_at_once() {
        let hub = Hub::default();
        let (phone, mut queue) = hub.connect(true, || json!({ "event": "hello" }));
        let (_window, mut window) = hub.connect(false, || json!({ "event": "hello" }));
        queue.try_recv().unwrap();
        window.try_recv().unwrap();
        let pace = Duration::from_millis(150);
        phone.outbound.lock().pace = pace;
        // The hello opened a grace period; let it pass.
        std::thread::sleep(PACE_GRACE);
        let turn = |status: &str, text: &str| json!({ "threadId": "t1", "turn": { "id": "u1", "status": status, "text": text } });

        hub.broadcast("turn", turn("running", "v1"));
        assert_eq!(text_of(queue.try_recv()), "v1");
        hub.broadcast("turn", turn("running", "v2"));
        hub.broadcast("turn", turn("running", "v3"));
        assert!(
            queue.try_recv().is_err(),
            "the next snapshot waits for the pace"
        );
        std::thread::sleep(pace);
        assert_eq!(
            text_of(queue.try_recv()),
            "v3",
            "only the latest one is sent"
        );

        // A turn that ended does not wait.
        hub.broadcast("turn", turn("done", "v4"));
        assert_eq!(text_of(queue.try_recv()), "v4");

        // A state event lets the waiting snapshot follow it.
        hub.broadcast("turn", turn("running", "v5"));
        assert!(queue.try_recv().is_err());
        hub.broadcast("thread", json!({ "thread": { "id": "t1" } }));
        let event: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(event["event"], "thread");
        assert_eq!(text_of(queue.try_recv()), "v5");

        // The windows on this PC are not paced.
        hub.broadcast("turn", turn("running", "v6"));
        let latest = std::iter::from_fn(|| window.try_recv().ok()).last();
        assert_eq!(
            text_of(latest.ok_or(tokio::sync::mpsc::error::TryRecvError::Empty)),
            "v6"
        );

        // The data saver makes the pace longer.
        phone.set_saver(true);
        assert_eq!(phone.outbound.lock().pace, SAVER_PACE);
        phone.set_saver(false);
        assert_eq!(phone.outbound.lock().pace, PHONE_PACE);
    }

    #[test]
    fn subagent_items_are_left_out_while_the_panel_is_closed() {
        let hub = Hub::default();
        let (_open, mut wide) = hub.connect(false, || json!({ "event": "hello" }));
        let (closed, mut narrow) = hub.connect(true, || json!({ "event": "hello" }));
        wide.try_recv().unwrap();
        narrow.try_recv().unwrap();
        closed.set_subagent_items(false);
        hub.broadcast(
            "subagent",
            json!({ "threadId": "t1", "subagent": {
                "id": "s1", "status": "running", "items": [{ "type": "agent", "text": "long" }]
            } }),
        );
        let full: Value = serde_json::from_str(&wide.try_recv().unwrap()).unwrap();
        assert_eq!(full["subagent"]["items"].as_array().unwrap().len(), 1);
        assert!(full["subagent"].get("itemsOmitted").is_none());
        let lean: Value = serde_json::from_str(&narrow.try_recv().unwrap()).unwrap();
        assert_eq!(lean["subagent"]["items"], json!([]));
        assert_eq!(lean["subagent"]["itemsOmitted"], true);
        assert_eq!(lean["subagent"]["status"], "running");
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
