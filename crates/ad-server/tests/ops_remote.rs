//! Phones over Tailscale: a listener of their own with a token of its own, what they are
//! refused, and the firewall (a fake that only records what it is asked). The fake Tailscale
//! reports 127.0.0.2, so nothing leaves this PC.

mod common;

use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_server::ops::remote::RemoteOptions;
use ad_server::ops::remote::firewall::{Firewall, State};
use ad_server::ops::remote::tailscale::{Candidate, Peer, Status, Tailscale};
use ad_server::server::{self, Running};
use async_trait::async_trait;
use common::{FakeDesktop, Folder, TOKEN, Window, config, offline, open, start_config};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

const PHONE_ADDRESS: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
const DNS_NAME: &str = "test-pc.tail1234.ts.net";

struct FakeTailscale;

#[async_trait]
impl Tailscale for FakeTailscale {
    fn candidates(&self) -> Vec<Candidate> {
        vec![Candidate {
            address: PHONE_ADDRESS,
            name: "Tailscale".into(),
        }]
    }

    async fn status(&self) -> Option<Status> {
        Some(Status {
            running: true,
            ips: vec![PHONE_ADDRESS],
            dns_name: Some(DNS_NAME.into()),
            peers: vec![Peer {
                name: "phone".into(),
                os: "iOS".into(),
                online: true,
            }],
            login: Some("someone@example.com".into()),
        })
    }
}

/// Blocks until allowed; records every question.
#[derive(Default)]
struct FakeFirewall(Mutex<Vec<String>>);

#[async_trait]
impl Firewall for FakeFirewall {
    async fn check(&self, port: u16, address: &str) -> Option<State> {
        let mut asked = self.0.lock().unwrap();
        let allowed = asked.iter().any(|call| call.starts_with("allow"));
        asked.push(format!("check {address}:{port}"));
        Some(if allowed {
            State::Allowed
        } else {
            State::Blocked
        })
    }

    async fn allow(&self, port: u16, address: &str) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .push(format!("allow {address}:{port}"));
        Ok(())
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind((PHONE_ADDRESS, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn serve_remote(folder: &Folder, port: u16, firewall: Arc<FakeFirewall>) -> Running {
    let mut config = config(
        folder,
        "stamp",
        TOKEN,
        offline(),
        None,
        Arc::new(FakeDesktop::default()),
    );
    config.ops.remote = RemoteOptions {
        port,
        tailscale: Arc::new(FakeTailscale),
        firewall,
        addresses: None,
    };
    start_config(config).await
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A phone's connection; `host` is the name it used, which its page's origin carries too.
async fn dial(port: u16, token: &str, host: &str, origin: &str) -> Result<Socket, u16> {
    let mut request = format!("ws://{PHONE_ADDRESS}:{port}/ws?t={token}")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("host", host.parse().unwrap());
    headers.insert("origin", origin.parse().unwrap());
    match connect_async(request).await {
        Ok((socket, _)) => Ok(socket),
        Err(WsError::Http(response)) => Err(response.status().as_u16()),
        Err(other) => panic!("{other}"),
    }
}

async fn frame(socket: &mut Socket) -> Value {
    let message = tokio::time::timeout(Duration::from_secs(20), socket.next())
        .await
        .expect("no frame")
        .unwrap()
        .unwrap();
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

async fn ask(socket: &mut Socket, id: u64, method: &str) -> Value {
    let text = json!({ "id": id, "type": method }).to_string();
    socket.send(Message::text(text)).await.unwrap();
    loop {
        let reply = frame(socket).await;
        if reply["id"] == id {
            return reply;
        }
    }
}

/// The close code the server ends the connection with.
async fn closed_with(socket: &mut Socket) -> u16 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let message = tokio::time::timeout_at(deadline, socket.next())
            .await
            .expect("the phone was not disconnected");
        match message {
            Some(Ok(Message::Close(Some(close)))) => return close.code.into(),
            Some(Ok(_)) => {}
            other => panic!("closed without a code: {other:?}"),
        }
    }
}

/// The status and body of one request to the phones' listener.
async fn http(port: u16, method: &str, path: &str, host: &str) -> (u16, String) {
    let mut stream = TcpStream::connect((PHONE_ADDRESS, port)).await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    let status = answer.split(' ').nth(1).unwrap().parse().unwrap();
    let body = answer.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    (status, body.to_string())
}

fn token_of(url: &str) -> String {
    url.split_once("?t=").unwrap().1.to_string()
}

#[tokio::test]
async fn a_phone_uses_the_app_and_is_refused_what_belongs_to_the_pc() {
    let folder = Folder::new();
    let port = free_port();
    let firewall = Arc::new(FakeFirewall::default());
    let running = serve_remote(&folder, port, firewall.clone()).await;
    let mut window = Window::open(&running).await;
    assert_eq!(window.hello["remoteAccess"]["enabled"], false);
    assert_eq!(window.hello["remoteAccess"]["phase"], "off");
    assert_eq!(window.hello["remoteAccess"]["port"], port);

    let reply = window.ok("remote.set", json!({ "enabled": true })).await;
    let state = &reply["remoteAccess"];
    assert_eq!(state["phase"], "listening", "{state}");
    assert_eq!(state["addresses"], json!(["127.0.0.2"]));
    assert_eq!(state["dnsName"], DNS_NAME);
    assert_eq!(state["cli"], true);
    assert_eq!(state["peers"][0]["name"], "phone");
    let url = state["url"].as_str().unwrap().to_string();
    assert!(url.starts_with(&format!("http://127.0.0.2:{port}/?t=")));
    let token = token_of(&url);
    assert_eq!(token.len(), 48);
    assert!(state["qrSvg"].as_str().unwrap().starts_with("<svg"));
    let settings = running.app.backend.settings.get();
    assert!(settings.remote_access);
    window
        .wait_for("the firewall check", |frame| {
            frame["event"] == "remoteAccess" && frame["remoteAccess"]["firewall"] == "blocked"
        })
        .await;
    let reply = window.ok("remote.allowFirewall", json!({})).await;
    assert_eq!(reply["remoteAccess"]["firewall"], "allowed");
    assert!(
        firewall
            .0
            .lock()
            .unwrap()
            .contains(&format!("allow 127.0.0.2:{port}"))
    );

    // Only the phones' token, from the listener's own page.
    let host = format!("127.0.0.2:{port}");
    let origin = format!("http://{host}");
    assert_eq!(dial(port, TOKEN, &host, &origin).await.err(), Some(403));
    assert_eq!(dial(port, "wrong", &host, &origin).await.err(), Some(403));
    assert_eq!(
        dial(port, &token, &host, "http://evil.example").await.err(),
        Some(403)
    );
    let elsewhere = format!("evil.example:{port}");
    assert_eq!(
        dial(port, &token, &elsewhere, &format!("http://{elsewhere}"))
            .await
            .err(),
        Some(403)
    );
    // The phones' token opens nothing on the loopback listener.
    let local = format!("http://127.0.0.1:{}", running.port);
    assert_eq!(open(running.port, &token, &local).await.err(), Some(403));
    for name in [DNS_NAME.to_string(), "test-pc".to_string()] {
        let host = format!("{name}:{port}");
        let mut phone = dial(port, &token, &host, &format!("http://{host}"))
            .await
            .unwrap_or_else(|status| panic!("{host}: {status}"));
        frame(&mut phone).await;
    }

    let mut phone = dial(port, &token, &host, &origin).await.unwrap();
    let hello = frame(&mut phone).await["state"].clone();
    assert_eq!(hello["app"]["remote"], true);
    assert_eq!(hello["codexLogin"], json!({ "phase": "idle" }));
    assert_eq!(
        hello["remoteAccess"],
        json!({ "enabled": true, "phase": "listening", "viewer": true })
    );
    assert!(!hello.to_string().contains(&token));
    window
        .wait_for("the phone to be counted", |frame| {
            frame["event"] == "remoteAccess" && frame["remoteAccess"]["clients"] == 1
        })
        .await;
    for (id, method) in [
        "remote.set",
        "remote.rotate",
        "folder.pick",
        "system.openUrl",
        "codex.login",
    ]
    .into_iter()
    .enumerate()
    {
        let reply = ask(&mut phone, id as u64 + 1, method).await;
        assert_eq!(
            reply["error"], "この操作は PC の Agent Planet で行ってください",
            "{method}"
        );
    }
    assert_eq!(
        ask(&mut phone, 20, "no.such").await["error"],
        "unknown request: no.such"
    );
    let state = ask(&mut phone, 21, "state.get").await["result"].clone();
    assert_eq!(state["remoteAccess"]["viewer"], true);
    assert_eq!(ask(&mut phone, 22, "usage.get").await["ok"], true);

    // Over HTTP a phone gets the page, never the PC's endpoints.
    let (status, body) = http(port, "GET", "/api/ping", &host).await;
    assert_eq!(status, 200);
    assert!(body.contains("<title>ui</title>"), "{body}");
    let (status, _) = http(port, "POST", &format!("/api/quit?t={token}"), &host).await;
    assert_eq!(status, 405);
    let (status, _) = http(port, "POST", "/mcp/x", &host).await;
    assert_eq!(status, 405);
    let (status, body) = http(port, "GET", &format!("/api/auth?t={token}"), &host).await;
    assert_eq!((status, body.as_str()), (200, "ok"));
    let (status, _) = http(port, "GET", "/", "evil.example").await;
    assert_eq!(status, 421);

    // A new link disconnects the phones and ends the old one.
    let reply = window.ok("remote.rotate", json!({})).await;
    let next = token_of(reply["remoteAccess"]["url"].as_str().unwrap());
    assert_ne!(next, token);
    assert_eq!(closed_with(&mut phone).await, 4001);
    assert_eq!(dial(port, &token, &host, &origin).await.err(), Some(403));
    let saved = std::fs::read_to_string(folder.paths().home.join("remote.json")).unwrap();
    assert!(saved.contains(&next));
    let mut phone = dial(port, &next, &host, &origin).await.unwrap();
    frame(&mut phone).await;

    let reply = window.ok("remote.set", json!({ "enabled": false })).await;
    assert_eq!(reply["remoteAccess"]["phase"], "off");
    assert_eq!(reply["remoteAccess"]["url"], Value::Null);
    assert_eq!(closed_with(&mut phone).await, 4001);
    assert!(!running.app.backend.settings.get().remote_access);
    // The listener is gone.
    tokio::time::timeout(Duration::from_secs(5), async {
        while TcpStream::connect((PHONE_ADDRESS, port)).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("still listening");

    // The same link again after a restart.
    drop(window);
    running.stop().await.unwrap();
    let running = serve_remote(&folder, port, firewall).await;
    let mut window = Window::open(&running).await;
    let reply = window.ok("remote.set", json!({ "enabled": true })).await;
    assert_eq!(
        token_of(reply["remoteAccess"]["url"].as_str().unwrap()),
        next
    );
    running.stop().await.unwrap();
}

/// The texts a phone that takes changes (`d=1`) holds, by snapshot key.
type Bases = std::collections::HashMap<String, String>;

/// A frame a phone got, whether gzip-compressed (binary) or not, sent whole or as the change
/// from the last one under its key (`delta`), and its size on the wire.
async fn packed_frame(socket: &mut Socket, bases: &mut Bases) -> (Value, usize) {
    let (frame, size) = wire_frame(socket).await;
    if frame["event"] != "delta" {
        return (frame, size);
    }
    // As web/src/store.ts does, in UTF-16 units.
    let key = frame["key"].as_str().unwrap().to_string();
    let base: Vec<u16> = bases
        .remove(&key)
        .unwrap_or_default()
        .encode_utf16()
        .collect();
    let at = frame["at"].as_u64().unwrap() as usize;
    let cut = frame["cut"].as_u64().unwrap() as usize;
    let mut text = base[..at].to_vec();
    text.extend(frame["text"].as_str().unwrap().encode_utf16());
    text.extend(&base[at + cut..]);
    assert_eq!(text.len() as u64, frame["length"].as_u64().unwrap());
    let text = String::from_utf16(&text).unwrap();
    let whole = serde_json::from_str(&text).unwrap();
    if frame["done"] != true {
        bases.insert(key, text);
    }
    (whole, size)
}

async fn wire_frame(socket: &mut Socket) -> (Value, usize) {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(20), socket.next())
            .await
            .expect("no frame")
            .unwrap()
            .unwrap();
        let (text, size) = match message {
            Message::Text(text) => (text.to_string(), text.len()),
            Message::Binary(bytes) => {
                let mut text = String::new();
                std::io::Read::read_to_string(
                    &mut flate2::read::GzDecoder::new(&bytes[..]),
                    &mut text,
                )
                .unwrap();
                (text, bytes.len())
            }
            _ => continue,
        };
        return (serde_json::from_str(&text).unwrap(), size);
    }
}

/// What a phone downloaded while a turn ran.
struct Streamed {
    /// The bytes of the snapshots the server published.
    published: usize,
    downloaded: usize,
    snapshots: usize,
    elapsed: Duration,
}

/// Publishes a long turn the way the server does, a new snapshot every 60 ms for `steps`, then
/// its end, and reads what the phone gets until that end.
async fn stream_turn(
    running: &Running,
    phone: &mut Socket,
    bases: &mut Bases,
    turn_id: &str,
    steps: usize,
) -> Streamed {
    let started = std::time::Instant::now();
    // Tool results as large as real ones: this crate's source as file reads.
    let source = include_str!("../src/hub.rs");
    let mut items: Vec<Value> = (0..30)
        .map(|index| {
            json!({ "type": "tool", "id": format!("c{index}"), "name": "read", "status": "completed",
                "input": { "path": "src/hub.rs" }, "output": source })
        })
        .collect();
    items.push(json!({ "type": "agent", "id": "a1", "text": "" }));
    let publish = async {
        let mut published = 0;
        let mut text = String::new();
        for step in 0..=steps {
            text.push_str("送信キューの間引きを確かめています。");
            items.last_mut().unwrap()["text"] = Value::from(text.clone());
            let status = if step == steps { "done" } else { "running" };
            let frame = json!({ "threadId": "t1", "turn": { "id": turn_id, "status": status, "items": items } });
            published += frame.to_string().len() + r#","event":"turn""#.len();
            running.app.hub.broadcast("turn", frame);
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        published
    };
    let read = async {
        let (mut bytes, mut snapshots) = (0, 0);
        loop {
            let (frame, size) = packed_frame(phone, bases).await;
            bytes += size;
            if frame["event"] == "turn" {
                snapshots += 1;
                let text = frame["turn"]["items"][30]["text"].as_str().unwrap();
                assert!(text.ends_with("確かめています。"), "a whole snapshot");
                if frame["turn"]["status"] == "done" {
                    return (bytes, snapshots);
                }
            }
        }
    };
    let (published, (downloaded, snapshots)) = tokio::join!(publish, read);
    Streamed {
        published,
        downloaded,
        snapshots,
        elapsed: started.elapsed(),
    }
}

#[tokio::test]
async fn a_phone_downloads_little_while_it_watches_a_long_turn() {
    let folder = Folder::new();
    let port = free_port();
    let running = serve_remote(&folder, port, Arc::new(FakeFirewall::default())).await;
    let mut window = Window::open(&running).await;
    let reply = window.ok("remote.set", json!({ "enabled": true })).await;
    let token = token_of(reply["remoteAccess"]["url"].as_str().unwrap());
    let host = format!("127.0.0.2:{port}");
    let origin = format!("http://{host}");
    let mut phone = dial(port, &format!("{token}&z=gzip&d=1"), &host, &origin)
        .await
        .unwrap();
    let mut bases = Bases::new();
    let (hello, size) = packed_frame(&mut phone, &mut bases).await;
    assert_eq!(hello["event"], "hello");
    assert!(
        size * 3 < hello.to_string().len(),
        "the hello is compressed"
    );
    let watch = json!({ "id": 1, "type": "state.watch", "ids": ["t1"] });
    phone.send(Message::text(watch.to_string())).await.unwrap();
    assert_eq!(packed_frame(&mut phone, &mut bases).await.0["id"], 1);

    // A turn of about 750 KB answering for 50 steps: about 38 MB as the server publishes it.
    let streamed = stream_turn(&running, &mut phone, &mut bases, "u1", 50).await;
    let Streamed {
        published,
        downloaded,
        snapshots,
        elapsed,
    } = streamed;
    eprintln!(
        "phone: published {published} B, downloaded {downloaded} B in {snapshots} snapshots, {elapsed:?}"
    );
    let paced = elapsed.as_millis() as usize / 500 + 4;
    assert!(snapshots <= paced, "{snapshots} snapshots in {elapsed:?}");
    assert!(downloaded * 100 < published, "{downloaded} of {published}");
    assert!(bases.is_empty(), "the ended turn is forgotten");

    // The data saver: fewer still.
    let watch = json!({ "id": 2, "type": "state.watch", "ids": ["t1"], "saver": true });
    phone.send(Message::text(watch.to_string())).await.unwrap();
    assert_eq!(packed_frame(&mut phone, &mut bases).await.0["id"], 2);
    let streamed = stream_turn(&running, &mut phone, &mut bases, "u2", 50).await;
    let Streamed {
        published,
        downloaded,
        snapshots,
        elapsed,
    } = streamed;
    eprintln!(
        "saver: published {published} B, downloaded {downloaded} B in {snapshots} snapshots, {elapsed:?}"
    );
    let paced = elapsed.as_millis() as usize / 2_000 + 4;
    assert!(snapshots <= paced, "{snapshots} snapshots in {elapsed:?}");

    // A result the phone already holds is not sent again.
    let ask = json!({ "id": 3, "type": "state.ping", "etag": "" });
    phone.send(Message::text(ask.to_string())).await.unwrap();
    let first = packed_frame(&mut phone, &mut bases).await.0;
    assert_eq!(
        (first["id"].clone(), first["result"].clone()),
        (json!(3), Value::Null)
    );
    let etag = first["etag"].as_str().unwrap();
    let ask = json!({ "id": 4, "type": "state.ping", "etag": etag });
    phone.send(Message::text(ask.to_string())).await.unwrap();
    assert_eq!(
        packed_frame(&mut phone, &mut bases).await.0,
        json!({ "id": 4, "ok": true, "same": true })
    );
    running.stop().await.unwrap();
}

#[tokio::test]
async fn the_app_stays_up_while_phones_may_connect() {
    let folder = Folder::new();
    let running = serve_remote(&folder, free_port(), Arc::new(FakeFirewall::default())).await;
    let app = running.app.clone();
    app.backend
        .settings
        .mutate(|settings| {
            settings.remote_access = true;
            Ok(())
        })
        .unwrap();
    tokio::spawn(server::exit_when_idle(
        app.clone(),
        Duration::from_millis(50),
    ));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!app.shutdown.is_cancelled());
    app.backend
        .settings
        .mutate(|settings| {
            settings.remote_access = false;
            Ok(())
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), app.shutdown.cancelled())
        .await
        .expect("it exits once phones may not connect");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn without_tailscale_it_says_so() {
    let folder = Folder::new();
    let running = common::serve(&folder, "s", TOKEN).await;
    let mut window = Window::open(&running).await;
    let reply = window.ok("remote.set", json!({ "enabled": true })).await;
    assert_eq!(reply["remoteAccess"]["phase"], "no-tailscale");
    assert_eq!(reply["remoteAccess"]["cli"], false);
    let error = window.request("remote.allowFirewall", json!({})).await;
    assert_eq!(error.unwrap_err(), "スマホ用の待ち受けが始まっていません");
    window.ok("remote.set", json!({ "enabled": false })).await;
    running.stop().await.unwrap();
}
