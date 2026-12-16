//! The WebSocket behind the window and the phones (the old server/websocket.js): the origin and
//! token checks on the upgrade, the `hello` frame, and requests answered through the RPC table.
//! A phone (remote access) is refused what happens on the PC itself.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write as _;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use flate2::{Compression, write::GzEncoder};
use futures::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::hello;
use crate::http::{authorized, host_ok, query};
use crate::hub::{Client, Outgoing, Snapshot};
use crate::rpc::{AfterReply, Ctx};
use crate::server::Site;

const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const DEV_HOSTS: [&str; 2] = ["127.0.0.1:5173", "localhost:5173"];
/// Periodic WebSocket ping keeps NAT/Tailscale flows warm and detects half-open phone sockets.
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// Base write timeout for small frames; scaled up for large snapshots (`hello`, `thread.get`).
const WRITE_TIMEOUT_BASE: Duration = Duration::from_secs(30);
/// Upper bound on any single frame write so a wedged TCP peer still closes.
const WRITE_TIMEOUT_MAX: Duration = Duration::from_secs(180);
/// Close a connection that yields neither frames nor pong replies for three ping cycles.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(65);
/// A phone whose page asks for it (`/ws?z=gzip`) gets frames from this size up gzip-compressed,
/// as binary messages: axum's WebSocket has no permessage-deflate, which the old server used.
const GZIP_FROM: usize = 1024;
/// Larger frames are compressed off the async workers.
const GZIP_ASIDE_FROM: usize = 256 * 1024;
/// Snapshots whose text a phone that takes changes (`/ws?d=1`) holds. The page keeps twice as
/// many; both drop the least recently sent first, so it still has every one this side diffs against.
const MAX_BASES: usize = 16;

fn write_timeout(bytes: usize) -> Duration {
    // Allow at least ~64 KiB/s on top of the base timeout so large snapshots finish on slow links.
    let extra = Duration::from_secs((bytes / (64 * 1024)) as u64);
    WRITE_TIMEOUT_BASE
        .saturating_add(extra)
        .min(WRITE_TIMEOUT_MAX)
}

/// Actions that happen on the PC (dialogs, windows, the PC's browser, sign-in) or change remote
/// access or the installed app; a phone gets an explanation instead (docs/spec/protocol.md §1.4).
/// Build-and-restart is allowed on both.
pub const PC_ONLY: [&str; 15] = [
    "folder.pick",
    "workspace.open",
    "file.open",
    "system.openUrl",
    "chatgpt.login",
    "codex.login",
    "codex.cancel",
    "codex.logout",
    "chatgpt.logout",
    "remote.set",
    "remote.rotate",
    "remote.recheck",
    "remote.allowFirewall",
    "updates.installApp",
    "chatgpt.cancel",
];
const PC_ONLY_REFUSAL: &str = "この操作は PC の Agent Planet で行ってください";

/// Whether a phone is refused `method`.
fn pc_only(method: &str) -> bool {
    PC_ONLY.contains(&method)
}

/// Browsers let any page open a WebSocket to 127.0.0.1, so the page's origin must be the app's.
fn same_site(site: &Site, headers: &HeaderMap) -> bool {
    let text = |name| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase()
    };
    let (origin, host) = (text(header::ORIGIN), text(header::HOST));
    if site.remote {
        return host_ok(site, &host) && origin == format!("http://{host}");
    }
    let own = [
        format!("http://127.0.0.1:{}", site.port),
        format!("http://localhost:{}", site.port),
    ];
    let dev_origin = site.dev
        && DEV_HOSTS
            .iter()
            .any(|dev| origin == format!("http://{dev}"));
    (own.contains(&origin) || dev_origin)
        && (host_ok(site, &host) || (site.dev && DEV_HOSTS.contains(&host.as_str())))
}

pub async fn upgrade(
    State(site): State<Arc<Site>>,
    uri: Uri,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let upgrade = match upgrade {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };
    if !authorized(&site, &uri) || !same_site(&site, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade
        .max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |socket| connection(site, uri, socket))
}

async fn connection(site: Arc<Site>, uri: Uri, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let app = site.app.clone();
    let remote = site.remote;
    let mut packer = Packer {
        gzip: remote && query(&uri, "z").as_deref() == Some("gzip"),
        bases: (remote && query(&uri, "d").as_deref() == Some("1")).then(Vec::new),
    };
    let (client, mut frames) = app.hub.connect(
        remote,
        || json!({ "event": "hello", "state": hello::state_for(&app, remote) }),
    );
    if remote {
        // The link may have been replaced while this connection was being set up: nothing
        // else would disconnect it.
        if !authorized(&site, &uri) {
            client.kicked.cancel();
        }
        app.ops.remote.publish();
    }
    // Split reading and writing across tasks so outbound traffic on a slow phone link cannot
    // starve incoming requests (such as `state.ping` or `thread.create`).
    let done = CancellationToken::new();
    let writer = tokio::spawn({
        let done = done.clone();
        let kicked = client.kicked.clone();
        let shutdown = site.app.shutdown.clone();
        async move {
            let mut ping = tokio::time::interval(PING_INTERVAL);
            ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick fires immediately; wait one full interval before the first ping.
            ping.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = kicked.cancelled() => {
                        let close = CloseFrame { code: 4001, reason: "remote access ended".into() };
                        let _ = tokio::time::timeout(Duration::from_secs(3), sink.send(Message::Close(Some(close)))).await;
                        break;
                    }
                    _ = shutdown.cancelled() => {
                        let close = CloseFrame { code: 1001, reason: "shutting down".into() };
                        let _ = tokio::time::timeout(Duration::from_secs(3), sink.send(Message::Close(Some(close)))).await;
                        break;
                    }
                    _ = done.cancelled() => break,
                    // Ping runs ahead of queued data so continuous outbound traffic cannot starve
                    // keep-alive pings and trigger the read idle timeout.
                    _ = ping.tick(), if remote => {
                        if !matches!(tokio::time::timeout(WRITE_TIMEOUT_BASE, sink.send(Message::Ping(Bytes::new()))).await, Ok(Ok(()))) {
                            break;
                        }
                    }
                    frame = frames.recv() => {
                        let Some(frame) = frame else { break };
                        let Some(message) = packer.pack(frame).await else { break };
                        let limit = write_timeout(match &message {
                            Message::Binary(bytes) => bytes.len(),
                            Message::Text(text) => text.len(),
                            _ => 0,
                        });
                        if !matches!(tokio::time::timeout(limit, sink.send(message)).await, Ok(Ok(()))) {
                            break;
                        }
                    }
                }
            }
            done.cancel();
        }
    });
    loop {
        tokio::select! {
            // First, so that a revoked phone's next message is never handled.
            biased;
            _ = client.kicked.cancelled() => break,
            _ = site.app.shutdown.cancelled() => break,
            _ = done.cancelled() => break,
            received = next_message(&mut stream, remote) => match received {
                Some(Ok(Message::Text(text))) => receive(&site, &client, text.as_bytes()).await,
                Some(Ok(Message::Binary(bytes))) => receive(&site, &client, &bytes).await,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
            },
        }
    }
    done.cancel();
    let _ = writer.await;
    site.app.hub.disconnect(client.id);
    if remote {
        site.app.ops.remote.publish();
    }
    site.app.claude.drop_viewer(client.id);
}

/// How frames go to one page: as they are, or, for a phone that asks, large ones gzip-compressed
/// (`z=gzip`) and snapshots as what changed since the last one under their key (`d=1`).
struct Packer {
    gzip: bool,
    /// The text last sent under each snapshot key, most recent last; None: snapshots go whole.
    bases: Option<Vec<(String, String)>>,
}

impl Packer {
    async fn pack(&mut self, outgoing: Outgoing) -> Option<Message> {
        let frame = match (&mut self.bases, outgoing.snapshot) {
            (Some(bases), Some(snapshot)) => delta(bases, snapshot, outgoing.frame),
            _ => outgoing.frame,
        };
        if self.gzip {
            packed(frame).await
        } else {
            Some(Message::Text(frame.into()))
        }
    }
}

/// A snapshot as the change from the last one sent under its key: `{event: "delta", key, at, cut,
/// text, length, done}` replaces `cut` UTF-16 units at `at` of that text with `text`, which
/// gives `length` units (the page checks it); the first one under a key changes the empty text.
/// A running turn's snapshot differs from the one before in a few words near its end, but is
/// megabytes whole. `done`: the turn ended, and both sides forget the text.
fn delta(bases: &mut Vec<(String, String)>, snapshot: Snapshot, next: String) -> String {
    let base = bases
        .iter()
        .position(|(key, _)| *key == snapshot.key)
        .map(|at| bases.remove(at).1)
        .unwrap_or_default();
    let (at, cut, text) = changed(&base, &next);
    let frame = json!({
        "event": "delta", "key": snapshot.key, "at": at, "cut": cut, "text": text,
        "length": next.encode_utf16().count(), "done": snapshot.settled,
    })
    .to_string();
    if !snapshot.settled {
        bases.push((snapshot.key, next));
        if bases.len() > MAX_BASES {
            bases.remove(0);
        }
    }
    frame
}

/// The part of `next` between what it shares with `base` at the start and at the end: where it
/// starts and how much of `base` it replaces, both in UTF-16 units as JavaScript counts.
fn changed<'a>(base: &str, next: &'a str) -> (usize, usize, &'a str) {
    let (old, new) = (base.as_bytes(), next.as_bytes());
    let mut start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    // Equal bytes before `start`, so a boundary in one is a boundary in the other.
    while !next.is_char_boundary(start) {
        start -= 1;
    }
    let room = old.len().min(new.len()) - start;
    let mut end = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(room)
        .take_while(|(a, b)| a == b)
        .count();
    while !next.is_char_boundary(new.len() - end) {
        end -= 1;
    }
    let at = base[..start].encode_utf16().count();
    let cut = base[start..old.len() - end].encode_utf16().count();
    (at, cut, &next[start..new.len() - end])
}

/// A frame for a page that takes gzip: large ones compressed, small ones as they are. None if
/// the compressing task failed, which loses the frame: the connection is then closed, and the
/// page reconnects and reads everything again.
async fn packed(frame: String) -> Option<Message> {
    if frame.len() < GZIP_FROM {
        return Some(Message::Text(frame.into()));
    }
    let (frame, compressed) = if frame.len() >= GZIP_ASIDE_FROM {
        match tokio::task::spawn_blocking(move || {
            let compressed = gzip(&frame);
            (frame, compressed)
        })
        .await
        {
            Ok(done) => done,
            Err(_) => return None,
        }
    } else {
        let compressed = gzip(&frame);
        (frame, compressed)
    };
    Some(match compressed {
        Some(bytes) => Message::Binary(bytes.into()),
        None => Message::Text(frame.into()),
    })
}

fn gzip(text: &str) -> Option<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(text.as_bytes()).ok()?;
    encoder.finish().ok()
}

/// Reads the next WebSocket frame, bounding idle time on remote (phone) links where half-open
/// TCP sockets can otherwise linger indefinitely.
async fn next_message(
    stream: &mut futures::stream::SplitStream<WebSocket>,
    remote: bool,
) -> Option<Result<Message, axum::Error>> {
    if !remote {
        return stream.next().await;
    }
    tokio::time::timeout(READ_IDLE_TIMEOUT, stream.next())
        .await
        .ok()?
}

/// JavaScript's safe integers: the UI numbers its requests with them.
const MAX_ID: i64 = (1 << 53) - 1;

/// Frames that are not requests are ignored. A request's handler is polled once here, so what it
/// does before waiting happens in the order the frames arrived (terminal input must not reorder);
/// the rest runs on its own task, and finishes even if the window disconnects.
async fn receive(site: &Arc<Site>, client: &Client, raw: &[u8]) {
    let Ok(Value::Object(mut params)) = serde_json::from_slice::<Value>(raw) else {
        return;
    };
    let id = params
        .remove("id")
        .and_then(|id| id.as_i64())
        .filter(|id| id.abs() <= MAX_ID);
    let (Some(id), Some(Value::String(method))) = (id, params.remove("type")) else {
        return;
    };
    let etag = match params.remove("etag") {
        Some(Value::String(etag)) => Some(etag),
        _ => None,
    };
    if site.app.shutdown.is_cancelled() {
        client.send(&json!({ "id": id, "ok": false, "error": "アプリを終了しています" }));
        return;
    }
    let after_reply = AfterReply::default();
    let ctx = Ctx {
        app: site.app.clone(),
        client: client.clone(),
        after_reply: after_reply.clone(),
    };
    let (site, client) = (site.clone(), client.clone());
    // An unknown name is reported as such, to a phone too: the UI recognizes it.
    if client.remote && pc_only(&method) && site.rpc.has(&method) {
        client.send(&json!({ "id": id, "ok": false, "error": PC_ONLY_REFUSAL }));
        return;
    }
    let mut reply = Box::pin(async move {
        // A panicking handler must still answer, or the window waits forever.
        let call =
            AssertUnwindSafe(async { site.rpc.call(&method, ctx, Value::Object(params)).await });
        let frame = match call.catch_unwind().await {
            Ok(Ok(result)) => match &etag {
                Some(known) => tagged_reply(id, known, &result),
                None => json!({ "id": id, "ok": true, "result": result }).to_string(),
            },
            Ok(Err(error)) => {
                json!({ "id": id, "ok": false, "error": format!("{error:#}") }).to_string()
            }
            Err(_) => {
                tracing::error!("the handler of {method} panicked");
                json!({ "id": id, "ok": false, "error": "サーバー内部でエラーが起きました" })
                    .to_string()
            }
        };
        client.send_text(frame);
        after_reply.run();
    });
    if futures::poll!(&mut reply).is_pending() {
        tokio::spawn(reply);
    }
}

/// The reply to a request that gave `etag`, the tag of the result the page holds from an earlier
/// one: the same result again is not sent (`same`). Opening a task again, or coming back to the
/// page, reads the whole conversation, megabytes for a long one, and mostly nothing changed.
fn tagged_reply(id: i64, known: &str, result: &Value) -> String {
    let body = result.to_string();
    let tag = tag_of(&body);
    if tag == known {
        json!({ "id": id, "ok": true, "same": true }).to_string()
    } else {
        format!(r#"{{"id":{id},"ok":true,"etag":"{tag}","result":{body}}}"#)
    }
}

/// Changes with any change of `body`, as far as a 64-bit hash and the length can tell. Its keys
/// are fixed, so a tag holds while the app runs; another build may tag differently, which only
/// costs one full reply.
fn tag_of(body: &str) -> String {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    format!("{:016x}{:x}", hasher.finish(), body.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// What the page does with a delta frame (web/src/store.ts), in UTF-16 units.
    fn apply(base: &str, frame: &Value) -> String {
        let units: Vec<u16> = base.encode_utf16().collect();
        let (at, cut) = (
            frame["at"].as_u64().unwrap() as usize,
            frame["cut"].as_u64().unwrap() as usize,
        );
        let mut next = units[..at].to_vec();
        next.extend(frame["text"].as_str().unwrap().encode_utf16());
        next.extend(&units[at + cut..]);
        assert_eq!(next.len() as u64, frame["length"].as_u64().unwrap());
        String::from_utf16(&next).unwrap()
    }

    #[test]
    fn snapshots_go_as_changes_the_page_can_apply() {
        let mut bases = Vec::new();
        let mut held: HashMap<String, String> = HashMap::new();
        let snapshot = |key: &str, settled| Snapshot {
            key: key.into(),
            settled,
        };
        // Text growing at the end, a change in the middle, multi-byte and surrogate-pair
        // characters on both sides of a change, a shorter text, and the same text again.
        let texts = [
            r#"{"turn":{"items":[{"text":"作業"}],"status":"running"}}"#,
            r#"{"turn":{"items":[{"text":"作業中です😀"}],"status":"running"}}"#,
            r#"{"turn":{"items":[{"text":"作業中でした😀"}],"status":"running"}}"#,
            r#"{"turn":{"items":[{"text":"作業中でした😁!"}],"status":"running"}}"#,
            r#"{"turn":{"items":[{"text":"作"}],"status":"running"}}"#,
            r#"{"turn":{"items":[{"text":"作"}],"status":"running"}}"#,
        ];
        for text in texts {
            let frame: Value = serde_json::from_str(&delta(
                &mut bases,
                snapshot("turn:t1:u1", false),
                text.into(),
            ))
            .unwrap();
            assert_eq!(frame["event"], "delta");
            let base = held.remove("turn:t1:u1").unwrap_or_default();
            let next = apply(&base, &frame);
            assert_eq!(next, text);
            held.insert("turn:t1:u1".into(), next);
        }
        // The growing text costs only what was added.
        let frame: Value = serde_json::from_str(&delta(
            &mut bases,
            snapshot("turn:t1:u1", false),
            texts[5].replace("作", "作業を続けます"),
        ))
        .unwrap();
        assert_eq!(frame["text"], "業を続けます");
        // An ended turn is forgotten: the next one under its key is whole again.
        delta(&mut bases, snapshot("turn:t1:u1", true), "{}".into());
        assert!(bases.is_empty());
        let frame: Value = serde_json::from_str(&delta(
            &mut bases,
            snapshot("turn:t1:u1", false),
            "{}".into(),
        ))
        .unwrap();
        assert_eq!(
            (frame["at"].clone(), frame["cut"].clone()),
            (json!(0), json!(0))
        );
        // Only the most recently sent keys are held.
        for index in 0..MAX_BASES + 3 {
            delta(
                &mut bases,
                snapshot(&format!("k{index}"), false),
                "x".into(),
            );
        }
        assert_eq!(bases.len(), MAX_BASES);
        assert_eq!(bases[0].0, "k3");
    }

    #[test]
    fn a_known_result_is_not_sent_again() {
        let result = json!({ "turns": [{ "id": "u1", "text": "hello" }] });
        let first: Value = serde_json::from_str(&tagged_reply(1, "", &result)).unwrap();
        assert_eq!(first["result"], result);
        let tag = first["etag"].as_str().unwrap().to_string();
        let again: Value = serde_json::from_str(&tagged_reply(2, &tag, &result)).unwrap();
        assert_eq!(again, json!({ "id": 2, "ok": true, "same": true }));
        let changed = json!({ "turns": [{ "id": "u1", "text": "hello!" }] });
        let after: Value = serde_json::from_str(&tagged_reply(3, &tag, &changed)).unwrap();
        assert_eq!(after["result"], changed);
        assert_ne!(after["etag"], tag.as_str());
    }

    #[tokio::test]
    async fn large_frames_go_compressed_and_small_ones_as_text() {
        let small = r#"{"event":"settings"}"#.to_string();
        assert!(matches!(packed(small).await, Some(Message::Text(_))));
        for size in [4 * 1024, GZIP_ASIDE_FROM + 1] {
            let big = format!(r#"{{"event":"turn","text":"{}"}}"#, "abc ".repeat(size / 4));
            let Some(Message::Binary(bytes)) = packed(big.clone()).await else {
                panic!("not compressed");
            };
            assert!(bytes.len() < big.len() / 10);
            let mut text = String::new();
            std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&bytes[..]), &mut text)
                .unwrap();
            assert_eq!(text, big);
        }
    }

    #[test]
    fn pc_only_methods_are_refused_to_phones() {
        for method in ["remote.set", "folder.pick"] {
            assert!(pc_only(method), "{method}");
        }
        for method in ["thread.send", "app.restart", "usage.get"] {
            assert!(!pc_only(method), "{method}");
        }
    }
}
