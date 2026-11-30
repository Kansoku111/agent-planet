//! One instance per data folder (the old server/single-instance.js and data-lock.js). An idle
//! instance running older code is replaced, and the new one takes over its port and token so open
//! windows reconnect (and reload the new UI). A busy one is shown and replaced once it is idle.

use std::fs::File;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::config::AppPaths;
use crate::server::window_url;

/// What `/api/ping` calls this app. Not the old app's name, so neither takes the other over.
pub const APP_NAME: &str = "agent-planet";
/// The name before the rename: an instance still running under it holds the same data folder, so
/// it has to be recognised to be replaced.
const FORMER_APP_NAME: &str = "agent-desk-pi";

/// `server.json`: how to reach the instance serving a data folder.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerInfo {
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Ping {
    app: String,
    code_stamp: String,
    busy: bool,
    clients: usize,
}

/// The instance this launch replaced.
#[derive(Clone, Debug)]
pub struct Takeover {
    pub port: u16,
    pub token: String,
    /// Windows it had open: they reconnect by themselves, so no new one is needed.
    pub windows: usize,
}

/// The OS releases it when the process ends, however it ends.
#[derive(Debug)]
pub struct DataLock(#[allow(dead_code)] File);

#[derive(Debug)]
pub enum Claim {
    /// This launch serves the folder; keep the lock until nothing writes to it any more.
    Own {
        lock: DataLock,
        takeover: Option<Takeover>,
    },
    /// Another instance serves it; this launch is done.
    Defer,
}

pub fn try_lock(file: &Path) -> anyhow::Result<Option<DataLock>> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(file)
        .with_context(|| format!("cannot open {}", file.display()))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(DataLock(lock))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).context("cannot lock the data folder")
        }
    }
}

pub fn read_json<T: for<'de> Deserialize<'de>>(file: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// Replaces a file in one step, so a reader never sees half of it.
pub fn write_json<T: Serialize>(file: &Path, value: &T) -> anyhow::Result<()> {
    let temporary = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temporary, serde_json::to_vec(value)?)
        .and_then(|()| std::fs::rename(&temporary, file))
        .with_context(|| format!("cannot write {}", file.display()))
}

/// One request to an instance on this PC: status and body, or `None` when nothing answers in time.
/// Our own server answers with a content length and closes, so reading to the end is enough.
async fn request(port: u16, method: &str, path: &str) -> Option<(u16, String)> {
    let exchange = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.ok()?;
        let mut answer = Vec::new();
        // Another program may be on the port now; do not read it without end.
        stream.take(64 * 1024).read_to_end(&mut answer).await.ok()?;
        let answer = String::from_utf8(answer).ok()?;
        let (head, body) = answer.split_once("\r\n\r\n")?;
        let status = head.split(' ').nth(1)?.parse().ok()?;
        Some((status, body.to_string()))
    };
    tokio::time::timeout(Duration::from_millis(1500), exchange)
        .await
        .ok()?
}

async fn ping(port: u16) -> Option<Ping> {
    let (_, body) = request(port, "GET", "/api/ping").await?;
    serde_json::from_str::<Ping>(&body)
        .ok()
        .filter(|ping| ping.app == APP_NAME || ping.app == FORMER_APP_NAME)
}

struct Existing {
    info: ServerInfo,
    status: Ping,
}

/// The instance serving this folder, if one answers. It must also accept the token: after a crash
/// the port may belong to another data folder's instance.
async fn existing(paths: &AppPaths) -> Option<Existing> {
    let info: ServerInfo = read_json(&paths.server_info)?;
    let status = ping(info.port).await?;
    let (accepted, _) = request(info.port, "GET", &format!("/api/auth?t={}", info.token)).await?;
    (accepted == 200).then_some(Existing { info, status })
}

/// Asks an idle instance to exit and waits until it has; false when it would not.
async fn quit(info: &ServerInfo) -> bool {
    let answer = request(info.port, "POST", &format!("/api/quit?t={}", info.token)).await;
    if !matches!(answer, Some((200, body)) if body == "bye") {
        return false;
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if ping(info.port).await.is_none() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Successor {
    pid: u32,
    code_stamp: String,
}

pub struct Launch<'a> {
    pub paths: &'a AppPaths,
    pub code_stamp: &'a str,
    /// Shows an instance's window; `None` for `--no-open`.
    pub open_window: Option<&'a (dyn Fn(&str) + Send + Sync)>,
    /// How often a waiting launch looks at the busy instance again.
    pub poll: Duration,
    /// How long to wait for a launch that holds the lock but does not serve yet.
    pub lock_patience: Duration,
}

impl Launch<'_> {
    pub async fn claim(&self) -> anyhow::Result<Claim> {
        std::fs::create_dir_all(&self.paths.home).context("cannot create the data folder")?;
        let mut takeover = None;
        let mut waiting_for_lock = None;
        // `server.json` alone is not a lock: two cold starts can both miss it.
        loop {
            let mut running = existing(self.paths).await;
            let mut waited = false;
            while let Some(instance) = running.take() {
                let stale = instance.status.code_stamp != self.code_stamp;
                if stale && !instance.status.busy && quit(&instance.info).await {
                    tracing::info!("replaced an instance that was running older code");
                    takeover = Some(Takeover {
                        port: instance.info.port,
                        token: instance.info.token,
                        windows: instance.status.clients,
                    });
                    break;
                }
                let url = window_url(instance.info.port, &instance.info.token);
                let show = |url: &str| {
                    if let Some(open) = self.open_window {
                        open(url);
                    }
                };
                // The window opens once, on the instance the user can use right now.
                if !waited {
                    show(&url);
                }
                if !stale {
                    tracing::info!("already running: {url}");
                    return Ok(Claim::Defer);
                }
                // Idle yet it refused to quit (or it just went away).
                let now = if instance.status.busy {
                    Some(instance)
                } else {
                    existing(self.paths).await
                };
                if now.as_ref().is_some_and(|now| !now.status.busy) {
                    tracing::warn!(
                        "an instance running older code could not be replaced; using it: {url}"
                    );
                    if waited {
                        show(&url);
                    }
                    return Ok(Claim::Defer);
                }
                if !waited && self.successor_waiting() {
                    tracing::info!(
                        "an instance running older code is busy; another launch is already waiting to replace it"
                    );
                    return Ok(Claim::Defer);
                }
                let Some(busy) = now else { break };
                tracing::info!(
                    "an instance running older code is busy; replacing it once its tasks finish"
                );
                waited = true;
                // `None` (it went away or was replaced) falls through to the lock, which admits
                // one writer and makes this launch look again.
                running = self.wait_to_replace(&busy).await;
            }
            if let Some(lock) = try_lock(&self.paths.lock)? {
                return Ok(Claim::Own { lock, takeover });
            }
            if waiting_for_lock.get_or_insert_with(Instant::now).elapsed() > self.lock_patience {
                bail!(
                    "データフォルダーは別の起動処理が使用中です。しばらく待ってから起動し直してください。"
                );
            }
            // The launch that won has not written server.json yet.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Whether another launch of this same code is already waiting to replace the instance. It
    /// refreshes the file while it waits, so an old file is a launch that is gone.
    fn successor_waiting(&self) -> bool {
        let fresh = std::fs::metadata(&self.paths.successor)
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < self.poll * 3));
        fresh
            && read_json::<Successor>(&self.paths.successor).is_some_and(|other| {
                other.pid != std::process::id() && other.code_stamp == self.code_stamp
            })
    }

    /// Waits until a busy instance running older code is idle. `None` when it went away or
    /// something else replaced it.
    async fn wait_to_replace(&self, running: &Existing) -> Option<Existing> {
        let note = Successor {
            pid: std::process::id(),
            code_stamp: self.code_stamp.to_string(),
        };
        let found = loop {
            if let Err(error) = write_json(&self.paths.successor, &note) {
                tracing::warn!("{error:#}");
            }
            tokio::time::sleep(self.poll).await;
            match existing(self.paths).await {
                Some(now)
                    if now.info.port == running.info.port
                        && now.status.code_stamp != self.code_stamp =>
                {
                    if !now.status.busy {
                        break Some(now);
                    }
                }
                _ => break None,
            }
        };
        if read_json::<Successor>(&self.paths.successor)
            .is_some_and(|ours| ours.pid == std::process::id())
        {
            let _ = std::fs::remove_file(&self.paths.successor);
        }
        found
    }
}
