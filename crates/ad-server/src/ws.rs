//! The WebSocket behind the window (the old server/websocket.js): the origin and token checks on
//! the upgrade, the `hello` frame, and requests answered through the RPC table.
//!
//! Only the PC's own window can connect. A listener for phones must also refuse the old app's
//! PC-only methods (dialogs, windows, sign-in, remote access settings).

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};

use crate::hello;
use crate::http::{authorized, host_ok};
use crate::hub::Client;
use crate::rpc::{AfterReply, Ctx};
use crate::server::Site;

const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const DEV_HOSTS: [&str; 2] = ["127.0.0.1:5173", "localhost:5173"];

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
        .on_upgrade(move |socket| connection(site, socket))
}

async fn connection(site: Arc<Site>, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let app = site.app.clone();
    let (client, mut frames) = app
        .hub
        .connect(|| json!({ "event": "hello", "state": hello::full_state(&app) }));
    loop {
        tokio::select! {
            _ = site.app.shutdown.cancelled() => {
                let close = CloseFrame { code: 1001, reason: "shutting down".into() };
                let _ = sink.send(Message::Close(Some(close))).await;
                break;
            }
            frame = frames.recv() => {
                let Some(frame) = frame else { break };
                if sink.send(Message::Text(frame.into())).await.is_err() {
                    break;
                }
            }
            message = stream.next() => match message {
                Some(Ok(Message::Text(text))) => receive(&site, &client, text.as_bytes()).await,
                Some(Ok(Message::Binary(bytes))) => receive(&site, &client, &bytes).await,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
            },
        }
    }
    site.app.hub.disconnect(client.id);
    site.app.claude.drop_viewer(client.id);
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
