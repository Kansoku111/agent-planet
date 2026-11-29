//! The connected windows, and the phones of remote access: events go to all of them (or only to
//! this PC's windows), replies and terminal data to one.
//!
//! Every frame for a client goes through its one queue, so a client sees events and replies in the
//! order they were queued.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// One connection's sending side.
#[derive(Clone, Debug)]
pub struct Client {
    pub id: u64,
    /// A phone connected through remote access, not a window on this PC.
    pub remote: bool,
    frames: mpsc::UnboundedSender<String>,
    /// Cancelled to disconnect it (a new link, remote access off).
    pub kicked: CancellationToken,
}

impl Client {
    /// Silently dropped once the connection is gone.
    pub fn send(&self, frame: &Value) {
        let _ = self.frames.send(frame.to_string());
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
    pub fn connect(
        &self,
        remote: bool,
        hello: impl FnOnce() -> Value,
    ) -> (Client, mpsc::UnboundedReceiver<String>) {
        let (frames, queue) = mpsc::unbounded_channel();
        let mut clients = self.lock();
        clients.next += 1;
        let client = Client {
            id: clients.next,
            remote,
            frames,
            kicked: CancellationToken::new(),
        };
        client.send(&hello());
        clients.by_id.insert(client.id, client.clone());
        self.counted(&clients);
        (client, queue)
    }

    fn counted(&self, clients: &Clients) {
        let phones = clients.by_id.values().filter(|c| c.remote).count();
        self.phones.store(phones, Ordering::SeqCst);
        self.count.send_replace(clients.by_id.len() - phones);
    }

    pub fn disconnect(&self, id: u64) {
        let mut clients = self.lock();
        clients.by_id.remove(&id);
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
        frame.insert("event".into(), event.into());
        let text = Value::Object(frame).to_string();
        for client in self.lock().by_id.values() {
            if phones_too || !client.remote {
                let _ = client.frames.send(text.clone());
            }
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
}
