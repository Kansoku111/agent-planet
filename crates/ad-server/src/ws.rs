//! The WebSocket behind the window and the phones (the old server/websocket.js): the origin and
//! token checks on the upgrade, the `hello` frame, and requests answered through the RPC table.
//! A phone (remote access) is refused what happens on the PC itself.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::hello;
use crate::http::{authorized, host_ok};
use crate::hub::Client;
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
                        let limit = write_timeout(frame.len());
                        if !matches!(tokio::time::timeout(limit, sink.send(Message::Text(frame.into()))).await, Ok(Ok(()))) {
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
            Ok(Ok(result)) => json!({ "id": id, "ok": true, "result": result }),
            Ok(Err(error)) => json!({ "id": id, "ok": false, "error": format!("{error:#}") }),
            Err(_) => {
                tracing::error!("the handler of {method} panicked");
                json!({ "id": id, "ok": false, "error": "サーバー内部でエラーが起きました" })
            }
        };
        client.send(&frame);
        after_reply.run();
    });
    if futures::poll!(&mut reply).is_pending() {
        tokio::spawn(reply);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
