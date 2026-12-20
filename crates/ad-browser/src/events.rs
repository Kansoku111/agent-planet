use serde_json::{Value, json};
use std::{collections::VecDeque, fs::File, io::Write};

#[derive(Default)]
pub struct History {
    pub entries: VecDeque<(u64, u64, Value, usize)>,
    next: u64,
    bytes: usize,
}
impl History {
    fn add(&mut self, epoch: u64, v: Value) {
        let size = v.to_string().len();
        if size > 512 * 1024 {
            return;
        }
        self.next += 1;
        self.entries.push_back((self.next, epoch, v, size));
        self.bytes += size;
        while self.entries.len() > 300 || self.bytes > 2 * 1024 * 1024 {
            if let Some((_, _, _, n)) = self.entries.pop_front() {
                self.bytes -= n
            }
        }
    }
}
#[derive(Default)]
pub struct Events {
    pub epoch: u64,
    pub loaded: String,
    pub main_frame: String,
    pub same_document: u64,
    pub dialog: Option<Value>,
    pub chooser: Option<i64>,
    pub console: History,
    pub network: History,
    pub trace: Option<String>,
    pub heap: Option<File>,
    pub heap_error: Option<std::io::Error>,
}
impl Events {
    pub fn event(&mut self, method: &str, p: &Value) -> bool {
        match method {
            "Page.frameNavigated" if p["frame"]["parentId"].is_null() => {
                self.main_frame = p["frame"]["id"].as_str().unwrap_or_default().to_owned();
                self.epoch += 1;
                // A back/forward cache restore is already loaded; it has no new load event.
                if p["type"] == "BackForwardCacheRestore" {
                    self.loaded = "restored".into()
                } else {
                    self.loaded.clear()
                }
            }
            "Page.navigatedWithinDocument" if p["frameId"] == self.main_frame => {
                self.same_document += 1
            }
            "Page.lifecycleEvent" if p["name"] == "load" && p["frameId"] == self.main_frame => {
                self.loaded = p["loaderId"].as_str().unwrap_or_default().into()
            }
            "Page.javascriptDialogOpening" => self.dialog = Some(p.clone()),
            "Page.javascriptDialogClosed" => self.dialog = None,
            "Page.fileChooserOpened" => self.chooser = p["backendNodeId"].as_i64(),
            "Runtime.consoleAPICalled" => {
                let mut entry = p.clone();
                if entry["type"] == "warning" {
                    entry["type"] = json!("warn");
                }
                self.console.add(self.epoch, entry);
            }
            "Runtime.exceptionThrown" => self.console.add(
                self.epoch,
                json!({"type":"error","details":p["exceptionDetails"]}),
            ),
            "Log.entryAdded" => self.console.add(
                self.epoch,
                json!({"type":p["entry"]["level"],"entry":p["entry"]}),
            ),
            "Network.requestWillBeSent" => {
                self.network.add(
                    self.epoch + u64::from(p["type"] == "Document"),
                    json!({"requestId":p["requestId"],"request":p["request"],"type":p["type"]}),
                );
                return false;
            }
            "Network.loadingFailed" | "Network.responseReceived" => {
                let network = &mut self.network;
                if let Some((_, _, v, size)) = network
                    .entries
                    .iter_mut()
                    .rev()
                    .find(|(_, _, v, _)| v["requestId"] == p["requestId"])
                {
                    let response = &p["response"];
                    let extra = response.to_string().len();
                    if extra < 512 * 1024 && network.bytes + extra <= 2 * 1024 * 1024 {
                        v["response"] = response.clone();
                        *size += extra;
                        network.bytes += extra;
                    }
                    v["error"] = p["errorText"].clone();
                }
                return false;
            }
            "Tracing.tracingComplete" => self.trace = p["stream"].as_str().map(String::from),
            "HeapProfiler.addHeapSnapshotChunk" => {
                if let (Some(f), Some(s)) = (&mut self.heap, p["chunk"].as_str())
                    && let Err(e) = f.write_all(s.as_bytes())
                {
                    self.heap_error = Some(e);
                    self.heap = None;
                }
                return false;
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retained_messages_are_bounded_and_ids_never_recycle() {
        let mut e = Events::default();
        for n in 0..500 {
            e.event("Runtime.consoleAPICalled", &json!({"id":n}));
        }
        assert_eq!(e.console.entries.len(), 300);
        assert_eq!(e.console.entries.front().unwrap().0, 201);
        for _ in 0..10 {
            e.event(
                "Runtime.consoleAPICalled",
                &json!({"text":"a".repeat(300000)}),
            );
        }
        assert!(e.console.bytes <= 2 * 1024 * 1024);
        e.event("Page.frameNavigated", &json!({"frame":{"parentId":"main"}}));
        assert_eq!(e.epoch, 0);
        e.event("Page.frameNavigated", &json!({"frame":{}}));
        assert_eq!(e.epoch, 1);
    }
}
