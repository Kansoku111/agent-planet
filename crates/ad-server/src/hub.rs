//! The connected windows: events go to all of them, replies and terminal data to one.
//!
//! Every frame for a client goes through its one queue, so a client sees events and replies in the
//! order they were queued.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value};
use tokio::sync::{mpsc, watch};

/// One connection's sending side.
#[derive(Clone, Debug)]
pub struct Client {
    pub id: u64,
    frames: mpsc::UnboundedSender<String>,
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
    count: watch::Sender<usize>,
}

impl Default for Hub {
    fn default() -> Self {
        Hub {
            clients: Mutex::default(),
            count: watch::Sender::new(0),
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
        hello: impl FnOnce() -> Value,
    ) -> (Client, mpsc::UnboundedReceiver<String>) {
        let (frames, queue) = mpsc::unbounded_channel();
        let mut clients = self.lock();
        clients.next += 1;
        let client = Client {
            id: clients.next,
            frames,
        };
        client.send(&hello());
        clients.by_id.insert(client.id, client.clone());
        self.count.send_replace(clients.by_id.len());
        (client, queue)
    }

    pub fn disconnect(&self, id: u64) {
        let mut clients = self.lock();
        clients.by_id.remove(&id);
        self.count.send_replace(clients.by_id.len());
    }

    /// Sends `{ event, ...fields }` to every window. `fields` must be a JSON object, e.g.
    /// `broadcast("thread", json!({ "thread": summary }))` (names and fields: web/src/store.ts).
    pub fn broadcast(&self, event: &str, fields: Value) {
        let mut frame = match fields {
            Value::Object(fields) => fields,
            Value::Null => Map::new(),
            other => panic!("event fields must be an object: {other}"),
        };
        frame.insert("event".into(), event.into());
        let text = Value::Object(frame).to_string();
        for client in self.lock().by_id.values() {
            let _ = client.frames.send(text.clone());
        }
    }

    pub fn count(&self) -> usize {
        *self.count.borrow()
    }

    /// Follows the number of connected windows.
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
        let (client, mut queue) = hub.connect(|| json!({ "event": "hello" }));
        hub.broadcast("settings", json!({ "settings": {} }));
        assert_eq!(queue.try_recv().unwrap(), r#"{"event":"hello"}"#);
        let event: Value = serde_json::from_str(&queue.try_recv().unwrap()).unwrap();
        assert_eq!(event, json!({ "event": "settings", "settings": {} }));
        assert_eq!(hub.count(), 1);
        hub.disconnect(client.id);
        assert_eq!(hub.count(), 0);
    }
}
