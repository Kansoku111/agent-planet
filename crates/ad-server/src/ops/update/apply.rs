//! Putting a new release in place once the server that asked for it has ended, then starting it
//! on that server's port and token, so that open windows reconnect and reload by themselves
//! (the old scripts/apply-update.mjs, and app-restart.js for a plain restart). When anything
//! fails or the new version does not start, the old version is put back and started instead.
//!
//! It runs from a copy of the program in the data folder (`ad-server apply-update <plan>`),
//! since Windows keeps a running program's file locked.
//!
//! Unlike the old app, what a release replaces is moved aside (inside the install, so that it
//! is a rename) instead of copied and deleted: a program still running from the install (a
//! helper that has not ended yet) can be renamed but not deleted, so the old files can always
//! be put back.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use serde::{Deserialize, Serialize};

use super::{packages, process, release};
use crate::instance::{Takeover, read_json, write_json};

/// Top-level entries a release never replaces: they belong to the install.
const KEEP: [&str; 2] = ["node_modules", ".git"];
/// Where the replaced files wait until the new version runs.
const ASIDE: &str = ".update-previous";
const UPDATER: &str = "updater";
/// How long the handoff of a port and token stays good.
const HANDOFF_FOR: i64 = 30 * 60 * 1000;
const EXIT_PATIENCE: Duration = Duration::from_secs(90);
const LAUNCH_PATIENCE: Duration = Duration::from_secs(5 * 60);

/// What an update leaves in the data folder.
#[derive(Clone, Debug)]
pub struct Files {
    pub folder: PathBuf,
}

impl Files {
    pub fn new(home: &Path) -> Files {
        Files {
            folder: home.join("app-update"),
        }
    }

    pub fn download(&self) -> PathBuf {
        self.folder.join("download")
    }

    pub fn plan(&self) -> PathBuf {
        self.folder.join("plan.json")
    }

    /// A new copy of the program to apply a plan with. Each plan has its own: the applier of
    /// the update before may still be ending.
    fn new_updater(&self) -> PathBuf {
        let extension = if cfg!(windows) { ".exe" } else { "" };
        self.folder
            .join(format!("{UPDATER}-{}{extension}", ad_core::now_ms()))
    }

    /// The earlier copies; one that still runs stays until a later update.
    fn remove_old_updaters(&self) {
        let entries = std::fs::read_dir(&self.folder).into_iter().flatten();
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(UPDATER) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// The port and token the next start takes over.
    pub fn handoff(&self) -> PathBuf {
        self.folder.join("handoff.json")
    }

    /// Why the last update failed, read once by the next server.
    pub fn result(&self) -> PathBuf {
        self.folder.join("result.json")
    }

    pub fn log(&self) -> PathBuf {
        self.folder.join("update.log")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Handoff {
    pub port: u16,
    pub token: String,
    /// Open windows: they reconnect by themselves, so no new one is needed.
    pub windows: usize,
    #[serde(default)]
    pub at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Replace {
    /// The install, and the new release's files.
    pub root: PathBuf,
    pub payload: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    /// The data folder.
    pub home: PathBuf,
    /// Started afterwards, as `<program> launch <args>`.
    pub program: PathBuf,
    pub args: Vec<String>,
    /// The server that asked.
    pub pid: u32,
    pub from: String,
    pub to: String,
    pub handoff: Handoff,
    /// None restarts only.
    pub replace: Option<Replace>,
    /// A restart into a new build of a source checkout: the program it ran before (a copy),
    /// started instead when the new one does not start.
    #[serde(default)]
    pub fallback: Option<PathBuf>,
}

/// An update that did not happen.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Failure {
    pub from: String,
    pub to: String,
    pub error: String,
    pub at: i64,
    /// A new build that did not start, not a release.
    #[serde(default)]
    pub restart: bool,
}

/// The port and token left for this start by the one before it; good once.
pub fn take_handoff(home: &Path) -> Option<Takeover> {
    let file = Files::new(home).handoff();
    let handoff = read_json::<Handoff>(&file);
    let _ = std::fs::remove_file(&file);
    let handoff = handoff?;
    (ad_core::now_ms().saturating_sub(handoff.at) < HANDOFF_FOR).then_some(Takeover {
        port: handoff.port,
        token: handoff.token,
        windows: handoff.windows,
    })
}

/// Why the last update failed, once; None when it did not.
pub fn take_failure(home: &Path) -> Option<Failure> {
    let file = Files::new(home).result();
    let failure = read_json(&file);
    let _ = std::fs::remove_file(&file);
    failure
}

/// Starts a copy of `program` that applies `plan` once this process has ended.
pub fn start(plan: &Plan, program: &Path) -> anyhow::Result<()> {
    let files = Files::new(&plan.home);
    std::fs::create_dir_all(&files.folder).context("更新の作業フォルダーを作れません")?;
    files.remove_old_updaters();
    let updater = files.new_updater();
    std::fs::copy(program, &updater).context("更新用のプログラムを用意できません")?;
    // The plan holds the window token; the applier removes it as soon as it has read it.
    write_json(&files.plan(), plan)?;
    let mut command = std::process::Command::new(&updater);
    command
        .arg("apply-update")
        .arg(files.plan())
        .current_dir(&files.folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(crate::ops::CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    command
        .spawn()
        .context("更新用のプログラムを起動できません")?;
    Ok(())
}

struct Log(std::fs::File);

impl Log {
    fn line(&self, text: &str) {
        let _ = writeln!(&self.0, "{text}");
    }
}

/// Retries a file operation while the old server's helpers still let go of their files.
fn retry<T>(mut operation: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut attempt = 0;
    loop {
        match operation() {
            Err(error) if attempt < 20 && error.kind() != std::io::ErrorKind::NotFound => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(500));
            }
            result => return result,
        }
    }
}

fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn remove(path: &Path) -> std::io::Result<()> {
    let result = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(error) => Err(error),
    };
    match result {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::metadata(from)?.is_dir() {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy(&entry.path(), &to.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        // Windows keeps the modification time, as the code stamp expects of a copy.
        std::fs::copy(from, to).map(drop)
    }
}

/// A release's files put over an install, which can be undone until [`Swap::discard`].
struct Swap {
    root: PathBuf,
    aside: PathBuf,
    /// Old entries now in `aside`, and entries written from the release.
    moved: Vec<std::ffi::OsString>,
    placed: Vec<std::ffi::OsString>,
}

impl Swap {
    fn begin(root: &Path) -> anyhow::Result<Swap> {
        // What an earlier update could not remove then may go now.
        for entry in std::fs::read_dir(root)
            .context("インストール先を読めません")?
            .flatten()
        {
            if entry.file_name().to_string_lossy().starts_with(ASIDE) {
                let _ = remove(&entry.path());
            }
        }
        let mut aside = root.join(ASIDE);
        if exists(&aside) {
            aside = root.join(format!("{ASIDE}-{}", ad_core::now_ms()));
        }
        std::fs::create_dir_all(&aside).context("インストール先に書き込めません")?;
        Ok(Swap {
            root: root.to_path_buf(),
            aside,
            moved: Vec::new(),
            placed: Vec::new(),
        })
    }

    fn names(payload: &Path) -> anyhow::Result<Vec<std::ffi::OsString>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(payload).context("新しいファイルを読めません")?
        {
            let name = entry.context("新しいファイルを読めません")?.file_name();
            let text = name.to_string_lossy();
            if !KEEP.contains(&text.as_ref()) && !text.starts_with(ASIDE) {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }

    fn place(&mut self, payload: &Path) -> anyhow::Result<()> {
        let names = Swap::names(payload)?;
        for name in &names {
            let old = self.root.join(name);
            if exists(&old) {
                retry(|| std::fs::rename(&old, self.aside.join(name)))
                    .with_context(|| format!("{} を置き換えられません", old.display()))?;
                self.moved.push(name.clone());
            }
        }
        for name in names {
            let new = self.root.join(&name);
            self.placed.push(name.clone());
            retry(|| copy(&payload.join(&name), &new))
                .with_context(|| format!("{} を書き込めません", new.display()))?;
        }
        Ok(())
    }

    fn restore(&self) -> anyhow::Result<()> {
        let failed = self.aside.join("failed");
        for name in &self.placed {
            let new = self.root.join(name);
            if retry(|| remove(&new)).is_err() {
                // A program still running from it cannot be deleted, but it can be moved.
                let _ = std::fs::create_dir_all(&failed);
                retry(|| std::fs::rename(&new, failed.join(name)))
                    .with_context(|| format!("{} を取り除けません", new.display()))?;
            }
        }
        for name in &self.moved {
            let old = self.root.join(name);
            retry(|| std::fs::rename(self.aside.join(name), &old))
                .with_context(|| format!("{} を戻せません", old.display()))?;
        }
        Ok(())
    }

    fn discard(self) {
        if let Err(error) = remove(&self.aside) {
            // The next update removes it.
            tracing::warn!("cannot remove {}: {error}", self.aside.display());
        }
    }
}

/// Refuses to replace anything but an install of this app that does not hold the data folder.
fn check(replace: &Replace, home: &Path) -> anyhow::Result<()> {
    if release::release_info(&replace.root).is_none() {
        bail!(
            "{} は Agent Desk Pi の配布版ではないので、置き換えません",
            replace.root.display()
        );
    }
    let normal = |path: &Path| {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if cfg!(windows) {
            PathBuf::from(path.to_string_lossy().to_lowercase())
        } else {
            path
        }
    };
    let home = normal(home);
    for name in Swap::names(&replace.payload)? {
        if home.starts_with(normal(&replace.root.join(&name))) {
            bail!("データフォルダーが置き換える場所の中にあるので、更新できません");
        }
    }
    Ok(())
}

async fn wait_for_exit(pid: u32, log: &Log) -> anyhow::Result<()> {
    let deadline = Instant::now() + EXIT_PATIENCE;
    while process::alive(pid) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if !process::alive(pid) {
        return Ok(());
    }
    log.line(&format!("server {pid} is still running; ending it"));
    // Not its tree: this process was started by it.
    process::kill(pid);
    for _ in 0..40 {
        if !process::alive(pid) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    bail!("前の Agent Desk が終了しません")
}

/// Starts the app, which exits once it serves.
async fn launch(plan: &Plan, log: &Log) -> anyhow::Result<()> {
    launch_program(plan, &plan.program, log).await
}

async fn launch_program(plan: &Plan, program: &Path, log: &Log) -> anyhow::Result<()> {
    let handoff = Handoff {
        at: ad_core::now_ms(),
        ..plan.handoff.clone()
    };
    write_json(&Files::new(&plan.home).handoff(), &handoff)?;
    log.line("starting Agent Desk Pi");
    let output = || -> anyhow::Result<Stdio> { Ok(log.0.try_clone()?.into()) };
    let mut command = tokio::process::Command::new(program);
    command
        .arg("launch")
        .args(&plan.args)
        .current_dir(program.parent().unwrap_or(&plan.home))
        .stdin(Stdio::null())
        .stdout(output()?)
        .stderr(output()?)
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::ops::CREATE_NO_WINDOW);
    let started = match command.spawn() {
        Ok(mut child) => tokio::time::timeout(LAUNCH_PATIENCE, child.wait())
            .await
            .is_ok_and(|status| status.is_ok_and(|status| status.success())),
        Err(error) => {
            log.line(&format!("cannot run it: {error}"));
            false
        }
    };
    if !started {
        bail!("新しい版が起動しませんでした");
    }
    Ok(())
}

/// A new release's packages. Without npm, an install that never had them goes on without.
async fn install_packages(root: &Path, log: &Log) -> anyhow::Result<()> {
    log.line("npm ci");
    match packages::install(root, &log.0).await {
        Ok(()) => Ok(()),
        Err(packages::InstallError::NoNpm) if !root.join("node_modules").exists() => {
            log.line("npm is not installed; continuing without the packages");
            Ok(())
        }
        Err(packages::InstallError::NoNpm) => Err(anyhow!(
            "npm がないので、新しい版に必要なパッケージを入れられません"
        )),
        Err(packages::InstallError::Failed(error)) => Err(error),
    }
}

/// Replaces the install and starts it; on failure the old files are back when this returns.
async fn replace_and_launch(plan: &Plan, replace: &Replace, log: &Log) -> anyhow::Result<()> {
    check(replace, &plan.home)?;
    let mut swap = Swap::begin(&replace.root)?;
    let mut installed = false;
    let outcome = async {
        log.line("copying the new files");
        let placed = swap.place(&replace.payload);
        // Before the app runs again: its next download goes to the same folder.
        let _ = std::fs::remove_dir_all(Files::new(&plan.home).download());
        placed?;
        if packages::needed(&replace.root) {
            installed = true;
            install_packages(&replace.root, log).await?;
        }
        launch(plan, log).await
    }
    .await;
    let Err(error) = outcome else {
        swap.discard();
        return Ok(());
    };
    log.line(&format!(
        "update failed: {error:#}; restoring the previous version"
    ));
    swap.restore().map_err(|failure| {
        anyhow!(
            "元の版に戻せませんでした。古いファイルは {} にあります（{failure:#}）",
            swap.aside.display()
        )
    })?;
    if installed
        && packages::needed(&replace.root)
        && let Err(failure) = install_packages(&replace.root, log).await
    {
        log.line(&format!("npm ci (restore): {failure:#}"));
    }
    swap.discard();
    Err(error)
}

/// `apply-update <plan>`.
pub async fn run(plan_file: &Path) -> anyhow::Result<()> {
    let plan: Plan = read_json(plan_file).context("更新の指示を読めません")?;
    let _ = std::fs::remove_file(plan_file);
    let files = Files::new(&plan.home);
    // Emptied, then appended to: the programs started from here write to it too.
    let log = Log(std::fs::write(files.log(), "")
        .and_then(|()| std::fs::File::options().append(true).open(files.log()))
        .context("cannot write update.log")?);
    let what = match &plan.replace {
        Some(replace) => format!("{} → {} in {}", plan.from, plan.to, replace.root.display()),
        None => format!("restart of {}", plan.from),
    };
    log.line(&format!("[{}] {what}", chrono::Utc::now().to_rfc3339()));

    let exited = wait_for_exit(plan.pid, &log).await;
    let Some(replace) = &plan.replace else {
        exited?;
        let started = launch(&plan, &log).await;
        log.line(if started.is_ok() { "done" } else { "failed" });
        if let (Err(error), Some(fallback)) = (&started, &plan.fallback) {
            let failure = Failure {
                from: plan.from.clone(),
                to: plan.to.clone(),
                error: format!("{error:#}"),
                at: ad_core::now_ms(),
                restart: true,
            };
            if let Err(error) = write_json(&files.result(), &failure) {
                log.line(&format!("{error:#}"));
            }
            match launch_program(&plan, fallback, &log).await {
                Ok(()) => log.line("done: kept the previous build"),
                Err(failure) => log.line(&format!("launch (previous build): {failure:#}")),
            }
        }
        return started;
    };
    let outcome = match exited {
        Ok(()) => replace_and_launch(&plan, replace, &log).await,
        Err(error) => Err(error),
    };
    let Err(error) = outcome else {
        log.line("done");
        return Ok(());
    };
    log.line(&format!("update stopped: {error:#}"));
    // Written before the old version starts again, so that it can show what went wrong.
    let failure = Failure {
        from: plan.from.clone(),
        to: plan.to.clone(),
        error: format!("{error:#}"),
        at: ad_core::now_ms(),
        restart: false,
    };
    if let Err(error) = write_json(&files.result(), &failure) {
        log.line(&format!("{error:#}"));
    }
    if let Err(failure) = launch(&plan, &log).await {
        log.line(&format!("launch (previous version): {failure:#}"));
    }
    log.line("done: kept the previous version");
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(label: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("ad-apply-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn write(root: &Path, file: &str, text: &str) {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(root: &Path, file: &str) -> Option<String> {
        std::fs::read_to_string(root.join(file)).ok()
    }

    #[test]
    fn a_swap_replaces_the_release_entries_and_can_be_undone() {
        let base = folder("swap");
        let (root, payload) = (base.join("install"), base.join("new"));
        write(&root, "program", "old");
        write(&root, "web/old.js", "old");
        write(&root, "node_modules/kept", "kept");
        write(&root, "mine.txt", "the user's");
        write(&root, ".update-previous-1/left", "left over");
        write(&payload, "program", "new");
        write(&payload, "web/new.js", "new");
        write(&payload, "added", "new");
        write(&payload, "node_modules/other", "never copied");

        let mut swap = Swap::begin(&root).unwrap();
        assert!(!root.join(".update-previous-1").exists());
        swap.place(&payload).unwrap();
        assert_eq!(read(&root, "program").as_deref(), Some("new"));
        assert_eq!(read(&root, "web/new.js").as_deref(), Some("new"));
        assert_eq!(read(&root, "web/old.js"), None);
        assert_eq!(read(&root, "node_modules/kept").as_deref(), Some("kept"));
        assert_eq!(read(&root, "node_modules/other"), None);
        swap.restore().unwrap();
        assert_eq!(read(&root, "program").as_deref(), Some("old"));
        assert_eq!(read(&root, "web/old.js").as_deref(), Some("old"));
        assert_eq!(read(&root, "web/new.js"), None);
        assert_eq!(read(&root, "added"), None);
        assert_eq!(read(&root, "mine.txt").as_deref(), Some("the user's"));
        swap.discard();

        let mut swap = Swap::begin(&root).unwrap();
        swap.place(&payload).unwrap();
        swap.discard();
        assert_eq!(read(&root, "added").as_deref(), Some("new"));
        assert!(!root.join(ASIDE).exists());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn only_an_install_that_does_not_hold_the_data_is_replaced() {
        let base = folder("check");
        let replace = Replace {
            root: base.join("install"),
            payload: base.join("new"),
        };
        write(&replace.root, "web/x", "");
        write(&replace.payload, "web/x", "");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        // A source checkout, say.
        assert!(check(&replace, &home).is_err());
        write(
            &replace.root,
            release::RELEASE_FILE,
            r#"{"name":"agent-desk-pi","version":"0.1.0"}"#,
        );
        check(&replace, &home).unwrap();
        let inside = replace.root.join("web").join("data");
        std::fs::create_dir_all(&inside).unwrap();
        assert!(check(&replace, &inside).is_err());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_handoff_is_good_once_and_not_for_long() {
        let home = folder("handoff");
        let files = Files::new(&home);
        std::fs::create_dir_all(&files.folder).unwrap();
        let mut handoff = Handoff {
            port: 7,
            token: "t".into(),
            windows: 2,
            at: ad_core::now_ms(),
        };
        write_json(&files.handoff(), &handoff).unwrap();
        let taken = take_handoff(&home).unwrap();
        assert_eq!((taken.port, taken.windows), (7, 2));
        assert!(take_handoff(&home).is_none());
        handoff.at -= HANDOFF_FOR + 1;
        write_json(&files.handoff(), &handoff).unwrap();
        assert!(take_handoff(&home).is_none());
        assert!(!files.handoff().exists());
        std::fs::remove_dir_all(home).unwrap();
    }
}
