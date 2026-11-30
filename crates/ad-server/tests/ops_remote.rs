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
