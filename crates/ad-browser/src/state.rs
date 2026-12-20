//! Only attach to the process and profile we launched, never to a port alone.
use crate::{Product, detect, launch, wire::Wire};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::{Instant, sleep, timeout};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub product: Product,
    pub state: PathBuf,
    pub profile: PathBuf,
    pub headless: bool,
}
#[derive(Serialize, Deserialize)]
struct Owner {
    product: String,
    profile: PathBuf,
    pid: u32,
    token: String,
    headless: bool,
    port: u16,
    endpoint: String,
}
fn active(profile: &Path) -> Option<(u16, String)> {
    let body = fs::read_to_string(profile.join("DevToolsActivePort")).ok()?;
    let mut lines = body.lines();
    Some((lines.next()?.parse().ok()?, lines.next()?.to_owned()))
}
impl Config {
    pub fn new(home: &Path, kind: &str, headless: bool) -> Result<Self> {
        let product = detect(kind)?;
        let dir = product.folder(home);
        Ok(Self {
            product,
            state: dir.join("chrome-tool.json"),
            profile: dir.join("chrome-tool-profile"),
            headless,
        })
    }
    async fn verify(&self, wire: &Wire, owner: &Owner) -> Result<()> {
        let flags = wire
            .root("Browser.getBrowserCommandLine", json!({}))
            .await?;
        let args = flags["arguments"]
            .as_array()
            .context("Missing browser command line")?;
        let flag = format!("--agent-planet-instance={}", owner.token);
        let dir = format!("--user-data-dir={}", owner.profile.display());
        ensure!(
            args.iter().any(|v| v == &flag) && args.iter().any(|v| v == &dir),
            "専用ブラウザーを確認できません"
        );
        let info = wire.root("SystemInfo.getProcessInfo", json!({})).await?;
        ensure!(
            info["processInfo"].as_array().is_some_and(|ps| ps
                .iter()
                .any(|p| p["type"] == "browser" && p["id"] == owner.pid)),
            "Browser process changed"
        );
        ensure!(
            owner.headless == self.headless,
            "表示モードを変更するには専用ブラウザーを閉じてください"
        );
        Ok(())
    }
    pub(crate) async fn connect(&self) -> Result<Wire> {
        let profile = std::path::absolute(&self.profile)?;
        fs::create_dir_all(&profile)?;
        fs::create_dir_all(self.state.parent().context("missing state directory")?)?;
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(profile.join("agent-planet.lock"))?;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(50)).await,
                Err(err) => return Err(err.into()),
            }
        }
        let old = fs::read(&self.state)
            .ok()
            .and_then(|b| serde_json::from_slice::<Owner>(&b).ok());
        let before = active(&profile);
        if let Some(ref owner) = old {
            ensure!(
                owner.product == self.product.kind && owner.profile == profile,
                "Browser state belongs to another product or profile"
            );
            if before.as_ref() == Some(&(owner.port, owner.endpoint.clone()))
                && let Ok(Ok(wire)) = timeout(
                    Duration::from_secs(2),
                    Wire::connect(owner.port, &owner.endpoint),
                )
                .await
            {
                self.verify(&wire, owner).await?;
                return Ok(wire);
            }
        }
        if let Some((port, _)) = &before
            && tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, *port))
                .await
                .is_ok()
        {
            bail!(
                "専用プロファイルの使用者を確認できません。ブラウザーを閉じてから再試行してください"
            )
        }
        let token = uuid::Uuid::new_v4().to_string();
        let mut directory = OsString::from("--user-data-dir=");
        directory.push(&profile);
        let mut args: Vec<OsString> = vec![
            directory,
            "--remote-debugging-port=0".into(),
            "--remote-debugging-address=127.0.0.1".into(),
            "--enable-automation".into(),
            // Windows can stall a capture for hundreds of ms waiting for the compositor.
            // Keep GPU APIs available; only the automation window uses software compositing.
            #[cfg(windows)]
            "--disable-gpu-compositing".into(),
            format!("--agent-planet-instance={token}").into(),
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            "--hide-crash-restore-bubble".into(),
        ];
        if self.headless {
            args.push("--headless=new".into())
        }
        args.push("about:blank".into());
        let pid = launch::start_detached(&self.product.program, &args)
            .context("ブラウザーを起動できません")?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Some((port, endpoint)) = active(&profile).filter(|v| Some(v) != before.as_ref())
                && let Ok(mut wire) = Wire::connect(port, &endpoint).await
            {
                let owner = Owner {
                    product: self.product.kind.clone(),
                    profile,
                    pid,
                    token,
                    headless: self.headless,
                    port,
                    endpoint,
                };
                self.verify(&wire, &owner).await?;
                // We alone hold the profile lock during a fresh launch. On reuse even
                // an empty tab could belong to another client, so never adopt it there.
                let targets = wire.root("Target.getTargets", json!({})).await?;
                let mut blanks = targets["targetInfos"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|t| {
                        t["type"] == "page"
                            && t["url"] == "about:blank"
                            && t["openerId"].is_null()
                            && t["attached"] == false
                    });
                if let Some(id) = blanks.next().and_then(|t| t["targetId"].as_str())
                    && blanks.next().is_none()
                {
                    wire.startup = Some(id.into())
                }
                ad_core::fs::write_atomic(
                    &self.state,
                    &serde_json::to_vec(&owner)?,
                    ad_core::fs::FileAccess::OwnerOnly,
                )?;
                return Ok(wire);
            }
            sleep(Duration::from_millis(35)).await;
        }
        bail!("{} の起動を確認できませんでした", self.product.kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn unknown_or_recycled_port_cannot_be_used() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir(&profile).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let endpoint = format!("/devtools/browser/{}", uuid::Uuid::new_v4());
        fs::write(
            profile.join("DevToolsActivePort"),
            format!("{port}\n{endpoint}"),
        )
        .unwrap();
        let cfg = Config {
            profile: profile.clone(),
            product: Product {
                kind: "brave".into(),
                program: dir.path().join("missing"),
            },
            state: dir.path().join("state"),
            headless: false,
        };
        assert!(
            cfg.connect()
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("使用者")
        );
        drop(listener.accept().await.unwrap());
        fs::write(
            &cfg.state,
            serde_json::to_vec(&Owner {
                port,
                endpoint,
                pid: 99,
                profile,
                token: "original".into(),
                product: "brave".into(),
                headless: false,
            })
            .unwrap(),
        )
        .unwrap();
        let fake = tokio::spawn(async move {
            use futures::{SinkExt, StreamExt};
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let msg = ws.next().await.unwrap().unwrap();
            let req: serde_json::Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            assert_eq!(req["method"], "Browser.getBrowserCommandLine");
            ws.send(
                json!({"id":req["id"],"result":{"arguments":["--agent-planet-instance=other"]}})
                    .to_string()
                    .into(),
            )
            .await
            .unwrap();
        });
        assert!(
            cfg.connect()
                .await
                .err()
                .unwrap()
                .to_string()
                .contains("確認できません")
        );
        fake.await.unwrap();
    }
}
