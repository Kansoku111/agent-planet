//! Using the app from a phone over Tailscale (the old server/remote.js): more listeners, on this
//! PC's tailnet addresses only (never the LAN or the internet), with a lasting token of their own
//! (the window's token changes with every launch). What a phone may not do is refused in
//! src/ws.rs.

pub mod firewall;
pub mod tailscale;

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::hub::Hub;
use crate::tasks::store::write_atomic;
use firewall::Firewall;
use tailscale::{Candidate, Status, Tailscale, pick_addresses};

const FILE: &str = "remote.json";
/// The old app listens on 47131; this one must not take its port.
pub const DEFAULT_PORT: u16 = 47161;
/// How often the addresses are looked at while remote access is on.
const POLL_EVERY: Duration = Duration::from_secs(15);
/// A restarting instance may still hold the port for a moment.
const LISTEN_ATTEMPTS: u32 = 12;

/// How remote access finds and opens its addresses. Tests put fakes here.
pub struct RemoteOptions {
    pub port: u16,
    pub tailscale: Arc<dyn Tailscale>,
    pub firewall: Arc<dyn Firewall>,
    /// Listen here instead of on what Tailscale reports: for checks without Tailscale. Only
    /// addresses of this machine ([`allowed_override`]).
    pub addresses: Option<Vec<Ipv4Addr>>,
}

impl RemoteOptions {
    pub fn system(port: u16) -> RemoteOptions {
        let program = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("agent-desk-pi"));
        RemoteOptions {
            port,
            tailscale: Arc::new(tailscale::System),
            firewall: Arc::new(firewall::Windows { program }),
            addresses: None,
        }
    }

    /// No Tailscale and no firewall: nothing of this PC is read.
    pub fn offline() -> RemoteOptions {
        RemoteOptions {
            port: DEFAULT_PORT,
            tailscale: Arc::new(Absent),
            firewall: Arc::new(Absent),
            addresses: None,
        }
    }
}

struct Absent;

#[async_trait]
impl Tailscale for Absent {
    fn candidates(&self) -> Vec<Candidate> {
        Vec::new()
    }

    async fn status(&self) -> Option<Status> {
        None
    }
}

#[async_trait]
impl Firewall for Absent {
    async fn check(&self, _port: u16, _address: &str) -> Option<firewall::State> {
        None
    }

    async fn allow(&self, _port: u16, _address: &str) -> Result<(), String> {
        Ok(())
    }
}

/// An address given by hand may only be this machine's loopback or Tailscale's range, so that
/// no setting can put the app on the LAN.
pub fn allowed_override(address: Ipv4Addr) -> bool {
    address.is_loopback() || tailscale::is_tailnet(address)
}

/// Serves the app on a listener for phones until the token is cancelled.
pub type Serve = Box<dyn Fn(TcpListener, CancellationToken) + Send + Sync>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Phase {
    #[default]
    Off,
    Listening,
    NoTailscale,
    /// Tailscale is there but stopped or signed out.
    Stopped,
    Error,
}

#[derive(Default)]
struct State {
    enabled: bool,
    token: Option<String>,
    phase: Phase,
    error: Option<String>,
    listeners: BTreeMap<Ipv4Addr, CancellationToken>,
    status: Option<Status>,
    /// The interfaces `status` was read for.
    status_for: Option<Vec<Candidate>>,
    firewall: Option<firewall::State>,
    /// The address `firewall` is about.
    firewall_for: Option<Ipv4Addr>,
    /// The link and its QR code.
    link: Option<(String, String)>,
    /// Cancelled when remote access is turned off.
    polling: Option<CancellationToken>,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    token: String,
}

struct Wiring {
    serve: Serve,
    closing: CancellationToken,
}

pub struct RemoteAccess {
    file: PathBuf,
    options: RemoteOptions,
    hub: Arc<Hub>,
    state: Mutex<State>,
    /// Turning on and off, a new token and a refresh run one at a time.
    working: tokio::sync::Mutex<()>,
    /// One firewall check at a time.
    checking: tokio::sync::Mutex<()>,
    /// Orders the frames, so that an older state never arrives after a newer one.
    publishing: Mutex<()>,
    wiring: OnceLock<Wiring>,
}

fn valid_token(token: &str) -> bool {
    token.len() == 48
        && token
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A QR code of the link as SVG: black on white with a margin of two modules.
fn qr_svg(text: &str) -> Option<String> {
    use qrcode::{Color, EcLevel, QrCode};
    const MARGIN: usize = 2;
    let code = QrCode::with_error_correction_level(text, EcLevel::M).ok()?;
    let width = code.width();
    let mut path = String::new();
    for (at, color) in code.to_colors().into_iter().enumerate() {
        if color == Color::Dark {
            let (x, y) = (at % width + MARGIN, at / width + MARGIN);
            path.push_str(&format!("M{x} {y}h1v1h-1z"));
        }
    }
    let size = width + 2 * MARGIN;
    Some(format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {size} {size}\" \
         shape-rendering=\"crispEdges\"><path fill=\"#ffffff\" d=\"M0 0h{size}v{size}H0z\"/>\
         <path fill=\"#000000\" d=\"{path}\"/></svg>"
    ))
}

fn listen_error(error: &std::io::Error, port: u16) -> String {
    match error.kind() {
        ErrorKind::AddrInUse => format!("ポート {port} を別のアプリが使っています"),
        ErrorKind::PermissionDenied => format!("ポート {port} で待ち受ける権限がありません"),
        _ => format!("待ち受けを開始できませんでした（{error}）"),
    }
}

async fn listen(address: Ipv4Addr, port: u16) -> std::io::Result<TcpListener> {
    let mut attempt = 1;
    loop {
        match TcpListener::bind((address, port)).await {
            Err(error) if error.kind() == ErrorKind::AddrInUse && attempt < LISTEN_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            other => return other,
        }
    }
}

impl RemoteAccess {
    pub fn open(home: &Path, options: RemoteOptions, hub: Arc<Hub>) -> Arc<RemoteAccess> {
        let file = home.join(FILE);
        let token = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Saved>(&bytes).ok())
            .map(|saved| saved.token)
            .filter(|token| valid_token(token));
        Arc::new(RemoteAccess {
            file,
            options,
            hub,
            state: Mutex::new(State {
                token,
                ..State::default()
            }),
            working: tokio::sync::Mutex::new(()),
            checking: tokio::sync::Mutex::new(()),
            publishing: Mutex::default(),
            wiring: OnceLock::new(),
        })
    }

    /// How the server serves a phone's listener, and when everything closes.
    pub(crate) fn wire(&self, serve: Serve, closing: CancellationToken) {
        let _ = self.wiring.set(Wiring { serve, closing });
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `RemoteAccessState` as a window on this PC sees it. Takes no lock of the hub: the hello
    /// frame is built while the hub is locked.
    pub fn view(&self) -> Value {
        let clients = self.hub.remote_count();
        let state = self.lock();
        let status = state.status.as_ref();
        let addresses: Vec<String> = state.listeners.keys().map(ToString::to_string).collect();
        json!({
            "enabled": state.enabled,
            "phase": state.phase,
            "error": state.error,
            "port": self.options.port,
            "addresses": addresses,
            "dnsName": status.and_then(|status| status.dns_name.as_deref()),
            "cli": status.is_some(),
            "peers": status.map(|status| &status.peers),
            "login": status.and_then(|status| status.login.as_deref()),
            "firewall": state.firewall,
            "url": state.link.as_ref().map(|(url, _)| url),
            "qrSvg": state.link.as_ref().map(|(_, svg)| svg),
            "clients": clients,
        })
    }

    /// What a phone is told about remote access: only that it is connected.
    pub fn viewer() -> Value {
        json!({ "enabled": true, "phase": "listening", "viewer": true })
    }

    /// Tells the windows on this PC; a phone must not get the link.
    pub fn publish(&self) {
        let _order = self
            .publishing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let view = self.view();
        self.hub
            .broadcast_local("remoteAccess", json!({ "remoteAccess": view }));
    }

    /// The Host headers a phone may use: a listened address or this PC's MagicDNS names.
    pub fn host_ok(&self, host: &str) -> bool {
        let port = self.options.port;
        let host = host.to_ascii_lowercase();
        let Some(name) = host.strip_suffix(&format!(":{port}")) else {
            return false;
        };
        let state = self.lock();
        let dns_name = state.status.as_ref().and_then(|s| s.dns_name.as_deref());
        state
            .listeners
            .keys()
            .any(|address| address.to_string() == name)
            || dns_name.is_some_and(|dns| name == dns || dns.split('.').next() == Some(name))
    }

    /// Whether `given` is the phones' token (compared without stopping at the first
    /// difference); never while remote access is off.
    pub fn token_matches(&self, given: &str) -> bool {
        let state = self.lock();
        let Some(token) = state.token.as_ref().filter(|_| state.enabled) else {
            return false;
        };
        given.len() == token.len()
            && given
                .bytes()
                .zip(token.bytes())
                .fold(0, |difference, (a, b)| difference | (a ^ b))
                == 0
    }

    pub async fn start(self: &Arc<Self>) -> anyhow::Result<()> {
        let _one = self.working.lock().await;
        let has_token = self.lock().token.is_some();
        if !has_token {
            self.new_token()?;
        }
        let closing = self
            .wiring
            .get()
            .context("the server is not ready")?
            .closing
            .clone();
        let polling = closing.child_token();
        {
            let mut state = self.lock();
            state.enabled = true;
            if let Some(old) = state.polling.replace(polling.clone()) {
                old.cancel();
            }
        }
        self.refresh_listeners().await;
        let remote = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(POLL_EVERY) => {}
                    _ = polling.cancelled() => return,
                }
                remote.refresh().await;
            }
        });
        Ok(())
    }

    /// Turns remote access off and disconnects the phones.
    pub async fn stop(&self) {
        let _one = self.working.lock().await;
        {
            let mut state = self.lock();
            let token = state.token.take();
            if let Some(polling) = state.polling.take() {
                polling.cancel();
            }
            for (_, listener) in std::mem::take(&mut state.listeners) {
                listener.cancel();
            }
            *state = State {
                token,
                ..State::default()
            };
        }
        self.hub.kick_remote();
        self.publish();
    }

    /// A new link; phones that used the old one are disconnected.
    pub async fn rotate(self: &Arc<Self>) -> anyhow::Result<()> {
        let _one = self.working.lock().await;
        self.new_token()?;
        self.hub.kick_remote();
        self.update_link();
        self.publish();
        Ok(())
    }

    /// Saved before it replaces the one in use: a failed save must neither revoke the old link
    /// nor leave one that is gone after a restart.
    fn new_token(&self) -> anyhow::Result<()> {
        let token = crate::server::new_token()?;
        let bytes = serde_json::to_vec(&Saved {
            token: token.clone(),
        })?;
        write_atomic(&self.file, &bytes)?;
        self.lock().token = Some(token);
        Ok(())
    }

    /// True when the link changed.
    fn update_link(&self) -> bool {
        let port = self.options.port;
        let mut state = self.lock();
        let url = match (state.listeners.keys().next(), &state.token) {
            (Some(address), Some(token)) => Some(format!("http://{address}:{port}/?t={token}")),
            _ => None,
        };
        if state.link.as_ref().map(|(url, _)| url) == url.as_ref() {
            return false;
        }
        state.link = url.and_then(|url| qr_svg(&url).map(|svg| (url, svg)));
        true
    }

    /// Asks Tailscale and the firewall again: after it was installed or signed in, or a phone
    /// joined.
    pub async fn recheck(self: &Arc<Self>) {
        {
            // Waits for a refresh that may have read Tailscale before the change.
            let _one = self.working.lock().await;
            {
                let mut state = self.lock();
                state.status_for = None;
                state.firewall_for = None;
            }
            self.refresh_listeners().await;
        }
        self.check_firewall().await;
        self.publish();
    }

    pub async fn refresh(self: &Arc<Self>) {
        let _one = self.working.lock().await;
        self.refresh_listeners().await;
    }

    /// The addresses to listen on now.
    async fn wanted(&self) -> Vec<Ipv4Addr> {
        if let Some(addresses) = &self.options.addresses {
            return addresses
                .iter()
                .copied()
                .filter(|address| allowed_override(*address))
                .collect();
        }
        let candidates = self.options.tailscale.candidates();
        // Tailscale is asked again only when the interfaces changed (or it did not answer).
        let known = self.lock().status_for.as_ref() == Some(&candidates);
        if !known {
            let status = self.options.tailscale.status().await;
            let mut state = self.lock();
            state.status_for = status.is_some().then(|| candidates.clone());
            state.status = status;
        }
        pick_addresses(&candidates, self.lock().status.as_ref())
    }

    /// With `working` held.
    async fn refresh_listeners(self: &Arc<Self>) {
        if !self.lock().enabled {
            return;
        }
        let Some(wiring) = self.wiring.get() else {
            return;
        };
        let before = self.view();
        let wanted = self.wanted().await;
        self.lock().listeners.retain(|address, listener| {
            let keep = wanted.contains(address);
            if !keep {
                listener.cancel();
            }
            keep
        });
        let mut failed = None;
        for address in &wanted {
            if self.lock().listeners.contains_key(address) {
                continue;
            }
            match listen(*address, self.options.port).await {
                Ok(listener) => {
                    let closing = wiring.closing.child_token();
                    self.lock().listeners.insert(*address, closing.clone());
                    (wiring.serve)(listener, closing);
                    tracing::info!(
                        "remote access: listening on {address}:{}",
                        self.options.port
                    );
                }
                Err(error) => failed = Some(listen_error(&error, self.options.port)),
            }
        }
        {
            let mut state = self.lock();
            let listening = !state.listeners.is_empty();
            state.phase = if listening {
                Phase::Listening
            } else if failed.is_some() {
                Phase::Error
            } else if state.status.as_ref().is_some_and(|status| !status.running) {
                Phase::Stopped
            } else {
                Phase::NoTailscale
            };
            state.error = failed.filter(|_| !listening);
            if !listening {
                state.firewall = None;
                state.firewall_for = None;
            }
        }
        self.update_link();
        if self.view() != before {
            self.publish();
        }
        // In the background: PowerShell takes a few seconds.
        let remote = self.clone();
        tokio::spawn(async move {
            if remote.check_firewall().await {
                remote.publish();
            }
        });
    }

    /// Checks the firewall once for each address listened on; true when the answer changed.
    async fn check_firewall(&self) -> bool {
        let _one = self.checking.lock().await;
        let address = {
            let mut state = self.lock();
            let first = state.listeners.keys().next().copied();
            match first {
                Some(address) if state.firewall_for != Some(address) => {
                    state.firewall_for = Some(address);
                    address
                }
                _ => return false,
            }
        };
        let found = self
            .options
            .firewall
            .check(self.options.port, &address.to_string())
            .await;
        let mut state = self.lock();
        if state.firewall_for != Some(address) || !state.enabled || state.firewall == found {
            return false;
        }
        state.firewall = found;
        true
    }

    /// Lets phones through the Windows Firewall (Windows asks for an admin's OK).
    pub async fn allow_firewall(&self) -> anyhow::Result<()> {
        let address = self.lock().listeners.keys().next().copied();
        let address = address.context("スマホ用の待ち受けが始まっていません")?;
        let allowed = self
            .options
            .firewall
            .allow(self.options.port, &address.to_string())
            .await;
        self.lock().firewall_for = None;
        self.check_firewall().await;
        self.publish();
        allowed.map_err(anyhow::Error::msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_qr_code_has_a_margin_of_two_modules() {
        let svg = qr_svg("http://100.70.0.1:47161/?t=abc").unwrap();
        assert!(svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 "));
        // The first dark module is the finder pattern's corner.
        assert!(svg.contains("d=\"M2 2h1v1h-1z"), "{svg}");
    }

    #[test]
    fn only_this_machine_or_tailscale_may_be_given_by_hand() {
        for (address, wanted) in [
            ("127.0.0.2", true),
            ("100.100.0.1", true),
            ("0.0.0.0", false),
            ("192.168.0.10", false),
        ] {
            assert_eq!(
                allowed_override(address.parse().unwrap()),
                wanted,
                "{address}"
            );
        }
    }
}
