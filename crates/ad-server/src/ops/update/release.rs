//! Where new releases of this app come from, and getting one ready (the old
//! server/app-update.js). A release is a zip made by scripts/pack-release.mjs.
//!
//! By default the app checks [`DEFAULT_REPOSITORY`]; [`REPOSITORY_ENV`] or the data folder's
//! [`SOURCE_FILE`] overrides it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;

use super::version;

/// The default GitHub repository where official releases are published.
pub const DEFAULT_REPOSITORY: &str = "Kansoku111/agent-planet";
/// `owner/name` of the GitHub repository to take releases from.
pub const REPOSITORY_ENV: &str = "AGENT_PLANET_UPDATE_REPO";
/// The same in the data folder: `{"repository": "owner/name", "apiUrl": "..."}`; `apiUrl`
/// (default: GitHub's) is for a server that answers like GitHub's releases API.
pub const SOURCE_FILE: &str = "update-source.json";
const GITHUB_API: &str = "https://api.github.com";

/// The name in a release's `release.json`, so that nothing else is ever installed.
pub const PACKAGE_NAME: &str = "agent-planet";
/// Marks an install made from a release, and says which version it is.
pub const RELEASE_FILE: &str = "release.json";
pub const PROGRAM_NAME: &str = if cfg!(windows) {
    "agent-planet.exe"
} else {
    "agent-planet"
};

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRIES: usize = 2;
/// The releases are a few tens of megabytes.
const MAX_ZIP: u64 = 1024 * 1024 * 1024;

pub fn asset_name(version: &str) -> String {
    format!("AgentPlanet-{version}-windows-x64.zip")
}

/// What `release.json` says.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseInfo {
    pub name: String,
    pub version: String,
}

/// The release info of a folder holding this app's release.
pub fn release_info(folder: &Path) -> Option<ReleaseInfo> {
    let bytes = std::fs::read(folder.join(RELEASE_FILE)).ok()?;
    serde_json::from_slice::<ReleaseInfo>(&bytes)
        .ok()
        .filter(|info| info.name == PACKAGE_NAME && version::is_version(&info.version))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub repository: String,
    api: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SourceFile {
    repository: String,
    #[serde(default)]
    api_url: Option<String>,
}

/// A server on this PC, where plain HTTP is safe.
fn is_local(url: &str) -> bool {
    url.strip_prefix("http://127.0.0.1")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with('/'))
}

fn checked(repository: String, api: String) -> anyhow::Result<Source> {
    let part = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    };
    if !repository
        .split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name))
    {
        bail!("更新の取得元は「owner/name」の形で指定してください");
    }
    if !api.starts_with("https://") && !is_local(&api) {
        bail!("更新の取得元の apiUrl は https で指定してください");
    }
    Ok(Source {
        repository,
        api: api.trim_end_matches('/').to_string(),
    })
}

impl Source {
    /// The configured source: `chosen` ([`REPOSITORY_ENV`]), else the data folder's
    /// [`SOURCE_FILE`], else `default` (the app passes [`DEFAULT_REPOSITORY`]; tests leave it
    /// `None` so they stay offline).
    pub fn read(
        home: &Path,
        chosen: Option<&str>,
        default: Option<&str>,
    ) -> anyhow::Result<Option<Source>> {
        if let Some(repository) = chosen.filter(|value| !value.is_empty()) {
            return checked(repository.to_string(), GITHUB_API.to_string()).map(Some);
        }
        let file = home.join(SOURCE_FILE);
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return match default.filter(|value| !value.is_empty()) {
                    Some(repository) => {
                        checked(repository.to_string(), GITHUB_API.to_string()).map(Some)
                    }
                    None => Ok(None),
                };
            }
            Err(error) => return Err(error).context(format!("{SOURCE_FILE} を読めません")),
        };
        // Editors on Windows may write a byte order mark.
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        let saved: SourceFile = serde_json::from_slice(bytes)
            .map_err(|error| anyhow!("{SOURCE_FILE} を読めません: {error}"))?;
        let api = saved.api_url.unwrap_or_else(|| GITHUB_API.to_string());
        checked(saved.repository, api).map(Some)
    }

    /// Files may come only over HTTPS; a source on this PC may also serve them itself.
    fn allows(&self, url: &str) -> bool {
        url.starts_with("https://") || (is_local(&self.api) && is_local(url))
    }
}

#[derive(Clone, Debug)]
pub struct Asset {
    pub url: String,
    /// `sha256:<hex>`, as GitHub reports it.
    pub digest: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub tag: String,
    /// The release's page.
    pub url: Option<String>,
    pub asset: Option<Asset>,
}

pub fn client() -> anyhow::Result<reqwest::Client> {
    // A generic name: nothing about the user goes with a request.
    reqwest::Client::builder()
        .user_agent(PACKAGE_NAME)
        .connect_timeout(Duration::from_secs(30))
        .build()
        .context("cannot make an HTTP client")
}

/// The newest published release (drafts and prereleases left out), or None. With `need_asset`,
/// releases without the zip are skipped: an install cannot take them.
pub async fn latest(
    client: &reqwest::Client,
    source: &Source,
    need_asset: bool,
) -> anyhow::Result<Option<Release>> {
    let url = format!(
        "{}/repos/{}/releases?per_page=20",
        source.api, source.repository
    );
    let response = client
        .get(url)
        .header("accept", "application/vnd.github+json")
        .header("x-github-api-version", "2022-11-28")
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .context("更新の取得元に接続できません")?;
    if !response.status().is_success() {
        bail!("GitHub が {} を返しました", response.status().as_u16());
    }
    let body = response.bytes().await.context("応答を受け取れません")?;
    let releases: Vec<Value> = serde_json::from_slice(&body).context("応答の形式が違います")?;
    Ok(pick(&releases, need_asset))
}

fn pick(releases: &[Value], need_asset: bool) -> Option<Release> {
    let mut best: Option<Release> = None;
    for release in releases {
        if release["draft"] == true || release["prerelease"] == true {
            continue;
        }
        let Some(tag) = release["tag_name"].as_str() else {
            continue;
        };
        let found = tag.strip_prefix('v').unwrap_or(tag);
        if !version::is_version(found)
            || best
                .as_ref()
                .is_some_and(|best| version::newer(&best.version, found).is_none())
        {
            continue;
        }
        let asset = release["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|asset| asset["name"] == asset_name(found).as_str())
            .and_then(|asset| {
                Some(Asset {
                    url: asset["browser_download_url"].as_str()?.to_string(),
                    digest: asset["digest"].as_str().map(str::to_string),
                })
            });
        if need_asset && asset.is_none() {
            continue;
        }
        best = Some(Release {
            version: found.to_string(),
            tag: tag.to_string(),
            url: release["html_url"]
                .as_str()
                .filter(|url| url.starts_with("https://"))
                .map(str::to_string),
            asset,
        });
    }
    best
}

fn expected_hash(digest: Option<&str>) -> Option<String> {
    let hex = digest?.strip_prefix("sha256:")?;
    (hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| hex.to_ascii_lowercase())
}

/// Writes the file at `url` to `file` and returns its SHA-256.
async fn download(client: &reqwest::Client, url: &str, file: &Path) -> anyhow::Result<String> {
    // One deadline covers all attempts and the pauses between them.
    let deadline = Instant::now() + DOWNLOAD_TIMEOUT;
    let mut retries = 0;
    let mut response = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("ダウンロードがタイムアウトしました");
        }
        let response = client
            .get(url)
            .timeout(remaining)
            .send()
            .await
            .context("ダウンロードに失敗しました")?;
        // GitHub's file servers time out now and then.
        if response.status().as_u16() == 504
            && retries < MAX_RETRIES
            && deadline.saturating_duration_since(Instant::now()) > RETRY_DELAY
        {
            retries += 1;
            tokio::time::sleep(RETRY_DELAY).await;
            continue;
        }
        if !response.status().is_success() {
            bail!(
                "ダウンロードに失敗しました（{}）",
                response.status().as_u16()
            );
        }
        break response;
    };
    let mut out = tokio::fs::File::create(file)
        .await
        .context("ダウンロードしたファイルを保存できません")?;
    let mut hash = Sha256::new();
    let mut size = 0u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .context("ダウンロードに失敗しました")?
    {
        size += chunk.len() as u64;
        if size > MAX_ZIP {
            bail!("配布用ファイルが大きすぎます");
        }
        hash.update(&chunk);
        out.write_all(&chunk)
            .await
            .context("ダウンロードしたファイルを保存できません")?;
    }
    out.flush()
        .await
        .context("ダウンロードしたファイルを保存できません")?;
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Unpacks a zip with the system's own tool.
async fn extract(zip: &Path, folder: &Path) -> anyhow::Result<()> {
    // Windows 10 and later ship bsdtar, which reads zip files and refuses paths that leave
    // the folder (Git's GNU tar on the PATH does not read zip files).
    let mut command = if cfg!(windows) {
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        let mut command =
            tokio::process::Command::new(Path::new(&system).join("System32").join("tar.exe"));
        command.arg("-xf").arg(zip).arg("-C").arg(folder);
        command
    } else {
        let mut command = tokio::process::Command::new("unzip");
        command.arg("-q").arg(zip).arg("-d").arg(folder);
        command
    };
    #[cfg(windows)]
    command.creation_flags(crate::ops::CREATE_NO_WINDOW);
    command
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(300), command.output())
        .await
        .context("配布用ファイルの展開が終わりません")?
        .context("配布用ファイルを展開できません")?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        bail!("配布用ファイルを展開できません: {}", message.trim());
    }
    Ok(())
}

/// The folder holding `release.json`: the zip's top level or its one folder.
fn package_root(folder: &Path) -> anyhow::Result<PathBuf> {
    if folder.join(RELEASE_FILE).is_file() {
        return Ok(folder.to_path_buf());
    }
    let folders: Vec<PathBuf> = std::fs::read_dir(folder)
        .context("展開したファイルを読めません")?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.is_dir())
        .collect();
    match folders.as_slice() {
        [one] if one.join(RELEASE_FILE).is_file() => Ok(one.clone()),
        _ => bail!("配布用ファイルに {RELEASE_FILE} がありません"),
    }
}

/// Downloads the release's zip into `folder`, checks it against the reported hash and unpacks
/// it; returns the folder with the new version's files.
pub async fn prepare(
    client: &reqwest::Client,
    source: &Source,
    release: &Release,
    folder: &Path,
) -> anyhow::Result<PathBuf> {
    let name = asset_name(&release.version);
    let Some(asset) = &release.asset else {
        bail!("{} に配布用のファイル（{name}）がありません", release.tag);
    };
    let expected =
        expected_hash(asset.digest.as_deref()).context("配布用ファイルのハッシュ値がありません")?;
    if !source.allows(&asset.url) {
        bail!("配布用ファイルの場所が https ではありません");
    }
    match std::fs::remove_dir_all(folder) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(error).context("前のダウンロードを消せません");
        }
        _ => {}
    }
    let files = folder.join("files");
    std::fs::create_dir_all(&files).context("ダウンロードの場所を作れません")?;
    let zip = folder.join(&name);
    if download(client, &asset.url, &zip).await? != expected {
        bail!("ダウンロードしたファイルが壊れています（ハッシュ値が一致しません）");
    }
    extract(&zip, &files).await?;
    let payload = package_root(&files)?;
    let matches = release_info(&payload).is_some_and(|info| info.version == release.version);
    if !matches || !payload.join(PROGRAM_NAME).is_file() {
        bail!("配布用ファイルの中身が {} ではありません", release.version);
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn source_prefers_env_then_file_then_default() {
        let home = std::env::temp_dir().join(format!("ad-update-source-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(Source::read(&home, None, None).unwrap(), None);
        assert_eq!(Source::read(&home, Some(""), None).unwrap(), None);
        let fallback = Source::read(&home, None, Some(DEFAULT_REPOSITORY))
            .unwrap()
            .unwrap();
        assert_eq!(fallback.repository, DEFAULT_REPOSITORY);
        assert_eq!(fallback.api, GITHUB_API);
        let named = Source::read(&home, Some("someone/app"), Some(DEFAULT_REPOSITORY))
            .unwrap()
            .unwrap();
        assert_eq!(named.repository, "someone/app");
        assert_eq!(named.api, GITHUB_API);

        let save = |text: &str| std::fs::write(home.join(SOURCE_FILE), text).unwrap();
        save("\u{feff}{\"repository\":\"a/b\",\"apiUrl\":\"http://127.0.0.1:1234/\"}");
        let local = Source::read(&home, None, Some(DEFAULT_REPOSITORY))
            .unwrap()
            .unwrap();
        assert_eq!(local.repository, "a/b");
        assert_eq!(local.api, "http://127.0.0.1:1234");
        assert!(local.allows("http://127.0.0.1:1234/app.zip"));
        assert!(!local.allows("http://example.com/app.zip"));
        assert!(!named.allows("http://127.0.0.1:1234/app.zip"));
        let overridden = Source::read(&home, Some("someone/app"), Some(DEFAULT_REPOSITORY))
            .unwrap()
            .unwrap();
        assert_eq!(overridden.repository, "someone/app");
        assert_eq!(overridden.api, GITHUB_API);
        for wrong in [
            "{\"repository\":\"a\"}",
            "{\"repository\":\"../b\"}",
            "{\"repository\":\"a/b?x\"}",
            "{\"repository\":\"a/b\",\"apiUrl\":\"http://example.com\"}",
            "{\"repository\":\"a/b\",\"apiUrl\":\"http://127.0.0.1.example.com\"}",
            "{\"repo\":\"a/b\"}",
            "not json",
        ] {
            save(wrong);
            assert!(
                Source::read(&home, None, Some(DEFAULT_REPOSITORY)).is_err(),
                "{wrong}"
            );
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_newest_published_release_is_picked() {
        let release = |tag: &str, extra: Value| {
            let version = tag.trim_start_matches('v');
            let mut value = json!({ "tag_name": tag, "html_url": "https://example.com/r",
                "assets": [{ "name": asset_name(version), "browser_download_url": "https://example.com/z",
                    "digest": "sha256:00" }] });
            for (key, field) in extra.as_object().unwrap() {
                value[key] = field.clone();
            }
            value
        };
        let releases = [
            release("v0.2.0", json!({})),
            release("v0.10.0", json!({ "assets": [] })),
            release("v0.9.0", json!({})),
            release("v1.0.0", json!({ "draft": true })),
            release("v2.0.0", json!({ "prerelease": true })),
            release("nightly", json!({})),
        ];
        assert_eq!(pick(&releases, false).unwrap().version, "0.10.0");
        let installable = pick(&releases, true).unwrap();
        assert_eq!(installable.version, "0.9.0");
        assert_eq!(installable.tag, "v0.9.0");
        assert!(pick(&[], false).is_none());
        assert_eq!(expected_hash(Some("sha256:00")), None);
        let hex = "A".repeat(64);
        assert_eq!(
            expected_hash(Some(&format!("sha256:{hex}"))),
            Some("a".repeat(64))
        );
    }
}
