//! The fingerprint of a workspace's source, and the check the user typed, run after a
//! worker finished (the old server/execution.js). No model is called here; a result says
//! that a command ran, not that the work is right.
//!
//! The old app also watched the folder while a command ran, to catch a change that was
//! undone before the end. That needs a file watcher this app does not have, so only the
//! fingerprints before and after are compared.

use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use ad_core::CancellationToken;
use anyhow::{Context as _, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::git::TooLarge;

/// How long a fingerprint may take unless the caller allows less.
pub const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(120);
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const FILES_MAX: usize = 100_000;
const TAIL_BYTES: u64 = 8000;
const OVERDUE: &str = "ソースの確認が制限時間を超えました。プロジェクト範囲や読み取りに時間のかかるファイルを確認してください。";
const TOO_MANY: &str = "検証対象が多すぎます。プロジェクト範囲を絞ってください";
const STOPPED: &str = "委託は停止されました";
/// Left out of a folder that is not a git repository.
const IGNORED: [&str; 8] = [
    ".git",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
    "coverage",
];
const IGNORED_CACHE: &str = ".cache";

/// A command that must succeed once a worker finished.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Check {
    pub id: String,
    pub command: String,
    #[serde(default = "here")]
    pub cwd: String,
    #[serde(default = "five_minutes")]
    pub timeout_ms: u64,
    /// A failure goes back to the worker without asking.
    #[serde(default)]
    pub auto_repair: bool,
}

fn here() -> String {
    ".".into()
}

fn five_minutes() -> u64 {
    300_000
}

impl Check {
    /// The one command a preset's start screen takes.
    pub fn typed(command: &str) -> Check {
        Check {
            id: "preset-check".into(),
            command: command.to_string(),
            cwd: here(),
            timeout_ms: five_minutes(),
            auto_repair: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckResult {
    #[serde(flatten)]
    pub check: Check,
    pub log: String,
    #[serde(default)]
    pub started_at: u64,
    #[serde(default)]
    pub finished_at: u64,
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// `passed`, `failed`, `timeout` or `cancelled`.
    pub status: String,
    #[serde(default)]
    pub tail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub source_changed: bool,
}

/// One verification, as kept in `result.json` and in the run.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Verification {
    pub id: String,
    pub owner_id: String,
    pub workspace: String,
    pub started_at: u64,
    #[serde(default)]
    pub finished_at: u64,
    /// `passed`, `failed`, `stale`, `unverified`, `cancelled` or `error`.
    pub status: String,
    #[serde(default)]
    pub checks: Vec<CheckResult>,
    #[serde(default)]
    pub source_hash: Option<String>,
    #[serde(default)]
    pub end_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub record: String,
}

impl Verification {
    pub fn new(owner_id: &str, workspace: &str, status: &str) -> Verification {
        let now = crate::tasks::model::now_ms();
        Verification {
            id: uuid::Uuid::new_v4().to_string(),
            owner_id: owner_id.to_string(),
            workspace: workspace.to_string(),
            started_at: now,
            finished_at: now,
            status: status.to_string(),
            checks: Vec::new(),
            source_hash: None,
            end_hash: None,
            skipped_reason: None,
            error: None,
            record: String::new(),
        }
    }

    /// Writes `result.json` where `record` says.
    pub async fn save(&self) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)?;
        let file = PathBuf::from(&self.record);
        tokio::task::spawn_blocking(move || {
            if let Some(folder) = file.parent() {
                std::fs::create_dir_all(folder)?;
            }
            crate::tasks::store::write_atomic(&file, &bytes)
        })
        .await?
    }
}

/// The files git tracks or would add; None where the folder is not a repository.
///
/// The folder is one a worker in the sandbox can write, its `.git/config` included, and this
/// runs outside the sandbox: the repository's settings must not make git start a program
/// (`core.fsmonitor`, as in `desktop::git`), and it takes no lock the worker's git could meet.
async fn git_files(folder: &Path) -> anyhow::Result<Option<Vec<String>>> {
    let mut command = tokio::process::Command::new("git");
    command
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false"])
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(folder)
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    super::no_window(&mut command);
    let output = match tokio::time::timeout(GIT_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Ok(Err(error)) => return Err(error).context("git を起動できません"),
        Err(_) => return Err(TooLarge(OVERDUE.into()).into()),
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.to_lowercase().contains("not a git repository") {
            return Ok(None);
        }
        bail!("git ls-files が失敗しました: {}", stderr.trim());
    }
    Ok(Some(
        output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect(),
    ))
}

struct Reading {
    deadline: Instant,
    cancel: CancellationToken,
}

impl Reading {
    fn go_on(&self) -> anyhow::Result<()> {
        if self.cancel.is_cancelled() {
            bail!(STOPPED);
        }
        if Instant::now() >= self.deadline {
            return Err(TooLarge(OVERDUE.into()).into());
        }
        Ok(())
    }
}

/// Every file of a folder that is not a repository, without what is generated.
fn walk(
    folder: &Path,
    relative: &str,
    reading: &Reading,
    found: &mut Vec<String>,
) -> anyhow::Result<()> {
    reading.go_on()?;
    for entry in std::fs::read_dir(folder.join(relative))? {
        reading.go_on()?;
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = match relative.is_empty() {
            true => name.clone(),
            false => format!("{relative}/{name}"),
        };
        if entry.file_type()?.is_dir() {
            if !IGNORED.contains(&name.as_str()) && name != IGNORED_CACHE {
                walk(folder, &path, reading, found)?;
            }
        } else {
            found.push(path);
        }
        if found.len() > FILES_MAX {
            return Err(TooLarge(TOO_MANY.into()).into());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn mode_bits(found: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    found.permissions().mode() & 0o111
}

#[cfg(not(unix))]
fn mode_bits(_: &std::fs::Metadata) -> u32 {
    0
}

fn digest_files(
    folder: &Path,
    mut names: Vec<String>,
    reading: &Reading,
) -> anyhow::Result<String> {
    use std::io::Read as _;
    names.sort();
    names.dedup();
    let mut digest = Sha256::new();
    let mut chunk = vec![0u8; 64 * 1024];
    for name in &names {
        reading.go_on()?;
        let inside = Path::new(name)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
        if !inside {
            bail!("検証対象がプロジェクト外です");
        }
        let file = folder.join(name);
        digest.update(name.as_bytes());
        digest.update([0]);
        match std::fs::symlink_metadata(&file) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                digest.update(b"deleted");
            }
            Err(error) => return Err(error).with_context(|| format!("{name} を確認できません")),
            Ok(found) if found.is_symlink() => {
                digest.update(b"link:");
                digest.update(std::fs::read_link(&file)?.to_string_lossy().as_bytes());
            }
            Ok(found) if found.is_file() => {
                digest.update(format!("{}:", mode_bits(&found)));
                let mut open =
                    std::fs::File::open(&file).with_context(|| format!("{name} を読めません"))?;
                loop {
                    reading.go_on()?;
                    let read = open.read(&mut chunk)?;
                    if read == 0 {
                        break;
                    }
                    digest.update(&chunk[..read]);
                }
            }
            Ok(_) => bail!(
                "ディレクトリ {name} の内容を追跡できません。サブモジュールはそのフォルダをプロジェクトとして開いてください"
            ),
        }
        digest.update([0]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// A fingerprint of the tracked and the not ignored files, deleted ones included. Git's
/// status alone does not tell apart the contents of untracked files.
pub async fn source_hash(
    folder: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> anyhow::Result<String> {
    let deadline = Instant::now() + timeout;
    let folder = PathBuf::from(folder);
    let reading = Reading {
        deadline,
        cancel: cancel.clone(),
    };
    let listed = tokio::select! {
        listed = tokio::time::timeout(timeout, git_files(&folder)) => match listed {
            Ok(listed) => listed?,
            Err(_) => return Err(TooLarge(OVERDUE.into()).into()),
        },
        _ = cancel.cancelled() => bail!(STOPPED),
    };
    tokio::task::spawn_blocking(move || {
        let names = match listed {
            Some(names) => names,
            None => {
                let mut found = Vec::new();
                walk(&folder, "", &reading, &mut found)?;
                found
            }
        };
        digest_files(&folder, names, &reading)
    })
    .await?
}

/// Ends the command and what it started.
async fn kill_tree(child: &mut tokio::process::Child) {
    let Some(id) = child.id() else { return };
    #[cfg(windows)]
    let mut kill = {
        let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let mut kill =
            tokio::process::Command::new(Path::new(&windows).join(r"System32\taskkill.exe"));
        kill.args(["/PID", &id.to_string(), "/T", "/F"]);
        kill
    };
    #[cfg(not(windows))]
    let mut kill = {
        let mut kill = tokio::process::Command::new("/bin/kill");
        kill.args(["-KILL", "--", &format!("-{id}")]);
        kill
    };
    kill.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    super::no_window(&mut kill);
    if !kill.status().await.is_ok_and(|status| status.success()) {
        let _ = child.start_kill();
    }
}

fn shell(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut shell = tokio::process::Command::new("pwsh");
        shell.args(["-NoProfile", "-NonInteractive", "-Command", command]);
        shell
    }
    #[cfg(not(windows))]
    {
        let mut shell = tokio::process::Command::new("/bin/sh");
        shell.args(["-c", command]);
        // Its own group, so that all of it can be ended.
        shell.process_group(0);
        shell
    }
}

fn tail_of(log: &Path) -> String {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(log)?;
        let size = file.metadata()?.len();
        file.seek(SeekFrom::Start(size.saturating_sub(TAIL_BYTES)))?;
        let mut bytes = Vec::new();
        file.take(TAIL_BYTES).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    String::from_utf8_lossy(&read().unwrap_or_default()).into_owned()
}

async fn run_check(
    folder: &str,
    check: &Check,
    run_dir: &Path,
    cancel: &CancellationToken,
) -> anyhow::Result<CheckResult> {
    let root = tokio::fs::canonicalize(folder).await?;
    let cwd = Path::new(folder).join(&check.cwd);
    if !tokio::fs::canonicalize(&cwd).await?.starts_with(&root) {
        bail!("検証の実行場所がプロジェクト外です");
    }
    let log = run_dir.join(format!("{}.log", check.id));
    let out = std::fs::File::create(&log)?;
    let mut result = CheckResult {
        check: check.clone(),
        log: log.to_string_lossy().into_owned(),
        started_at: crate::tasks::model::now_ms(),
        finished_at: 0,
        exit_code: None,
        status: "failed".into(),
        tail: String::new(),
        error: None,
        source_changed: false,
    };
    let mut command = shell(&check.command);
    command
        .current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .kill_on_drop(true);
    super::no_window(&mut command);
    match command.spawn() {
        Err(error) => result.error = Some(error.to_string()),
        Ok(mut child) => {
            let limit = Duration::from_millis(check.timeout_ms);
            let ended = tokio::select! {
                ended = child.wait() => Some(ended),
                _ = tokio::time::sleep(limit) => {
                    result.status = "timeout".into();
                    None
                }
                _ = cancel.cancelled() => None,
            };
            let ended = match ended {
                Some(ended) => ended,
                None => {
                    kill_tree(&mut child).await;
                    child.wait().await
                }
            };
            result.exit_code = ended.ok().and_then(|status| status.code());
            if cancel.is_cancelled() {
                result.status = "cancelled".into();
            } else if result.status != "timeout" && result.exit_code == Some(0) {
                result.status = "passed".into();
            }
        }
    }
    result.finished_at = crate::tasks::model::now_ms();
    // The end of the output for the reports; all of it is in the file.
    result.tail = tail_of(&log);
    Ok(result)
}

async fn run_all(
    verification: &mut Verification,
    checks: &[Check],
    run_dir: &Path,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let folder = verification.workspace.clone();
    let before = source_hash(&folder, SNAPSHOT_TIMEOUT, cancel).await?;
    verification.source_hash = Some(before.clone());
    let mut baseline = before.clone();
    let mut changed = false;
    for check in checks {
        if cancel.is_cancelled() {
            break;
        }
        let mut result = run_check(&folder, check, run_dir, cancel).await?;
        let after = source_hash(&folder, SNAPSHOT_TIMEOUT, cancel).await?;
        result.source_changed = baseline != after;
        changed |= result.source_changed;
        baseline = after;
        let passed = result.status == "passed";
        verification.checks.push(result);
        if !passed {
            break;
        }
    }
    let after = source_hash(&folder, SNAPSHOT_TIMEOUT, cancel).await?;
    changed |= baseline != after || before != after;
    verification.status = if cancel.is_cancelled() {
        "cancelled"
    } else if changed {
        "stale"
    } else if checks.is_empty() {
        "unverified"
    } else if verification
        .checks
        .iter()
        .all(|check| check.status == "passed")
    {
        "passed"
    } else {
        "failed"
    }
    .into();
    verification.end_hash = Some(after);
    Ok(())
}

/// Runs the checks in `workspace` and keeps their logs and result under `dir`.
pub async fn verify(
    dir: &Path,
    owner_id: &str,
    workspace: &str,
    checks: &[Check],
    cancel: &CancellationToken,
) -> anyhow::Result<Verification> {
    let mut verification = Verification::new(owner_id, workspace, "error");
    let run_dir = dir.join("runs").join(&verification.id);
    tokio::fs::create_dir_all(&run_dir).await?;
    if let Err(error) = run_all(&mut verification, checks, &run_dir, cancel).await {
        verification.error = Some(format!("{error:#}"));
        verification.status = match cancel.is_cancelled() {
            true => "cancelled",
            false => "error",
        }
        .into();
    }
    verification.finished_at = crate::tasks::model::now_ms();
    verification.record = run_dir.join("result.json").to_string_lossy().into_owned();
    verification.save().await?;
    Ok(verification)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> PathBuf {
        let folder = std::env::temp_dir().join(format!("ad-verify-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(folder.join("work")).unwrap();
        std::fs::write(folder.join("work").join("a.txt"), "a").unwrap();
        folder
    }

    async fn run(folder: &Path, command: &str, timeout_ms: u64) -> Verification {
        let work = folder.join("work").to_string_lossy().into_owned();
        let check = Check {
            timeout_ms,
            ..Check::typed(command)
        };
        let cancel = CancellationToken::new();
        verify(
            &folder.join("verification"),
            "run",
            &work,
            &[check],
            &cancel,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_check_passes_fails_or_makes_the_result_stale() {
        let folder = folder();
        let passed = run(&folder, "echo checked", 60_000).await;
        assert_eq!(passed.status, "passed", "{passed:?}");
        assert!(passed.checks[0].tail.contains("checked"));
        assert!(Path::new(&passed.record).is_file());

        let failed = run(&folder, "exit 3", 60_000).await;
        assert_eq!(failed.status, "failed", "{failed:?}");
        assert_eq!(failed.checks[0].exit_code, Some(3));

        // A command that changes the source says nothing about the source as it was.
        let stale = run(&folder, "echo more > b.txt", 60_000).await;
        assert_eq!(stale.status, "stale", "{stale:?}");
        assert!(stale.checks[0].source_changed);
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[tokio::test]
    async fn a_check_that_takes_too_long_is_ended() {
        let folder = folder();
        let slow = if cfg!(windows) {
            "Start-Sleep -Seconds 60"
        } else {
            "sleep 60"
        };
        let started = Instant::now();
        let result = run(&folder, slow, 1500).await;
        assert_eq!(result.checks[0].status, "timeout", "{result:?}");
        assert_eq!(result.status, "failed");
        assert!(started.elapsed() < Duration::from_secs(45));
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[tokio::test]
    async fn listing_files_does_not_start_what_the_repository_names() {
        let folder = folder();
        let work = folder.join("work");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&work)
                .output()
                .map(|output| output.status.success())
        };
        // Without git there is nothing to check.
        if !matches!(git(&["init", "-q", "."]), Ok(true)) {
            let _ = std::fs::remove_dir_all(&folder);
            return;
        }
        // A clean filter, and an index older than the files ("racily clean"), so that a git
        // command comparing the work tree would read a.txt through it.
        std::fs::write(work.join(".gitattributes"), "* filter=mark\n").unwrap();
        assert!(git(&["add", "a.txt"]).unwrap());
        std::fs::write(work.join("hook.sh"), "echo ran > marker\n").unwrap();
        assert!(git(&["config", "core.fsmonitor", "sh hook.sh"]).unwrap());
        assert!(git(&["config", "filter.mark.clean", "echo ran > marker; cat"]).unwrap());
        let index = std::fs::OpenOptions::new()
            .write(true)
            .open(work.join(".git/index"));
        let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1);
        index.unwrap().set_modified(long_ago).unwrap();
        let files = git_files(&work).await.unwrap().unwrap();
        assert!(files.contains(&"a.txt".to_string()), "{files:?}");
        assert!(!work.join("marker").exists());
        // The repository is set as described: status starts what it names.
        git(&["status", "--porcelain"]).unwrap();
        assert!(work.join("marker").exists());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[tokio::test]
    async fn the_fingerprint_follows_contents_and_skips_generated_folders() {
        let folder = folder();
        let work = folder.join("work");
        let path = work.to_string_lossy().into_owned();
        let cancel = CancellationToken::new();
        let hash = || source_hash(&path, SNAPSHOT_TIMEOUT, &cancel);
        let first = hash().await.unwrap();
        std::fs::create_dir_all(work.join("node_modules")).unwrap();
        std::fs::write(work.join("node_modules").join("x"), "x").unwrap();
        assert_eq!(hash().await.unwrap(), first);
        std::fs::write(work.join("a.txt"), "b").unwrap();
        assert_ne!(hash().await.unwrap(), first);
        let _ = std::fs::remove_dir_all(&folder);
    }
}
