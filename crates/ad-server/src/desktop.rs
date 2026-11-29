//! The PC's own dialogs and programs behind the file actions of the UI (the old
//! server/system.js and its PowerShell scripts), and the git state of a folder. Programs get
//! argument arrays, never a shell string; paths go to the scripts in the environment, so that
//! spaces, quotes and `&` stay literal.

use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::watch;

use crate::browser;

/// The old app's helpers, run with Windows PowerShell.
const PICK_FOLDER: (&str, &str) = (
    "pick-folder.ps1",
    include_str!("../scripts/pick-folder.ps1"),
);
const OPEN_FRONT: (&str, &str) = ("open-front.ps1", include_str!("../scripts/open-front.ps1"));
const OPEN_TERMINAL: (&str, &str) = (
    "open-terminal.ps1",
    include_str!("../scripts/open-terminal.ps1"),
);

/// How long a folder dialog may stay open.
const PICK_LIMIT: Duration = Duration::from_secs(10 * 60);
const OPEN_LIMIT: Duration = Duration::from_secs(15);
const GIT_LIMIT: Duration = Duration::from_secs(4);

/// How to open a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenHow {
    /// With its default app (a folder: in Explorer or Finder).
    Open,
    /// Selected in the folder that holds it.
    Reveal,
}

/// What the UI asks of the PC's desktop. Tests record the calls instead.
#[async_trait]
pub trait Desktop: Send + Sync {
    /// The platform's folder dialog; None when cancelled or when it cannot be shown.
    async fn pick_folder(&self, title: &str, initial: &Path) -> Option<String>;
    /// True when the window opened behind others (Windows refused to bring it forward).
    async fn open_file(&self, file: &Path, how: OpenHow) -> anyhow::Result<bool>;
    /// A terminal in `dir`, an existing folder.
    async fn open_terminal(&self, dir: &Path) -> anyhow::Result<()>;
}

/// Whether this platform can open a terminal in a folder.
pub fn has_terminal() -> bool {
    cfg!(any(windows, target_os = "macos"))
}

/// One folder dialog at a time: a request made while it is open gets its answer.
#[derive(Default)]
pub struct SharedPick {
    open: Arc<Mutex<Option<Answer>>>,
}

type Answer = watch::Receiver<Option<Option<String>>>;

/// Frees the slot when the dialog's task ends, however it ends.
struct Slot(Arc<Mutex<Option<Answer>>>);

impl Drop for Slot {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

impl SharedPick {
    pub async fn pick<F>(&self, dialog: impl FnOnce() -> F) -> Option<String>
    where
        F: Future<Output = Option<String>> + Send + 'static,
    {
        let mut answer = {
            let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            match &*open {
                Some(answer) => answer.clone(),
                None => {
                    let (sender, answer) = watch::channel(None);
                    *open = Some(answer.clone());
                    let slot = Slot(self.open.clone());
                    let dialog = dialog();
                    tokio::spawn(async move {
                        let chosen = dialog.await;
                        // Freed first, so that a request after the answer opens a new dialog.
                        drop(slot);
                        let _ = sender.send(Some(chosen));
                    });
                    answer
                }
            }
        };
        let chosen = answer.wait_for(Option::is_some).await.ok()?;
        chosen.clone().flatten()
    }
}

/// Runs a program to its end and returns what it printed; the error is what it said went wrong.
async fn output(mut command: Command, limit: Duration) -> anyhow::Result<String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = tokio::time::timeout(limit, command.output())
        .await
        .map_err(|_| anyhow!("時間内に終わりませんでした"))??;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        match said.trim() {
            "" => bail!("{}", output.status),
            said => bail!("{said}"),
        }
    }
    // PowerShell may print a byte order mark first.
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_start_matches('\u{feff}')
        .trim()
        .to_string())
}

/// The real desktop.
pub struct SystemDesktop {
    /// Where the helper scripts are written for PowerShell to run.
    scripts: PathBuf,
    picking: SharedPick,
}

impl SystemDesktop {
    pub fn new(scripts: PathBuf) -> Self {
        SystemDesktop {
            scripts,
            picking: SharedPick::default(),
        }
    }

    /// Writes a helper script unless the file already holds this version of it.
    fn script(&self, (name, text): (&str, &str)) -> anyhow::Result<PathBuf> {
        let path = self.scripts.join(name);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
            let write = || -> std::io::Result<()> {
                std::fs::create_dir_all(&self.scripts)?;
                let temporary = self
                    .scripts
                    .join(format!("{name}.{}.tmp", uuid::Uuid::new_v4()));
                std::fs::write(&temporary, text)?;
                std::fs::rename(&temporary, &path)
            };
            write().with_context(|| format!("{} を書き込めません", path.display()))?;
        }
        Ok(path)
    }

    /// Windows PowerShell running one of the helpers.
    fn powershell(&self, script: (&str, &str), options: &[&str]) -> anyhow::Result<Command> {
        let script = self.script(script)?;
        let mut command = Command::new("powershell.exe");
        command
            .arg("-NoProfile")
            .args(options)
            .args(["-ExecutionPolicy", "Bypass", "-File"])
            .arg(script)
            // A PowerShell 7 module path breaks Windows PowerShell; it builds its own.
            .env_remove("PSModulePath");
        Ok(command)
    }

    fn folder_dialog(&self, title: &str, initial: &Path) -> anyhow::Result<Command> {
        if cfg!(windows) {
            let mut command = self.powershell(PICK_FOLDER, &["-STA"])?;
            command
                .args(["-Title", title, "-Initial"])
                .arg(initial)
                .args(["-OkLabel", "フォルダーの選択"]);
            Ok(command)
        } else if cfg!(target_os = "macos") {
            let prompt = Value::from(title).to_string();
            let mut command = Command::new("osascript");
            command.args([
                "-e",
                &format!("POSIX path of (choose folder with prompt {prompt})"),
            ]);
            Ok(command)
        } else {
            let mut command = Command::new("zenity");
            let mut start = OsString::from("--filename=");
            start.push(initial);
            start.push("/");
            command
                .args(["--file-selection", "--directory"])
                .arg(format!("--title={title}"))
                .arg(start);
            Ok(command)
        }
    }
}

#[async_trait]
impl Desktop for SystemDesktop {
    async fn pick_folder(&self, title: &str, initial: &Path) -> Option<String> {
        let command = match self.folder_dialog(title, initial) {
            Ok(command) => command,
            Err(error) => {
                tracing::warn!("cannot show the folder dialog: {error:#}");
                return None;
            }
        };
        self.picking
            .pick(|| async move {
                // A cancelled dialog fails on macOS and Linux: both mean "nothing chosen".
                let mut chosen = output(command, PICK_LIMIT).await.ok()?;
                if cfg!(target_os = "macos") && chosen.len() > 1 {
                    chosen.truncate(chosen.trim_end_matches('/').len());
                }
                Some(chosen).filter(|chosen| !chosen.is_empty())
            })
            .await
    }

    async fn open_file(&self, file: &Path, how: OpenHow) -> anyhow::Result<bool> {
        let failed = match how {
            OpenHow::Reveal => "ファイルの場所を表示できませんでした",
            OpenHow::Open => "ファイルを開けませんでした",
        };
        if !cfg!(windows) {
            // Detached without a time limit: xdg-open may live as long as the app it started.
            let mac = cfg!(target_os = "macos");
            let program = if mac { "open" } else { "xdg-open" };
            let arguments: Vec<OsString> = match how {
                OpenHow::Reveal if mac => vec!["-R".into(), file.into()],
                OpenHow::Reveal => vec![file.parent().unwrap_or(file).into()],
                OpenHow::Open => vec![file.into()],
            };
            browser::detached(program, &arguments).map_err(|error| anyhow!("{failed}: {error}"))?;
            return Ok(false);
        }
        let mut command = self.powershell(OPEN_FRONT, &["-NonInteractive", "-STA"])?;
        if how == OpenHow::Reveal {
            command.arg("-Reveal");
        }
        command.env("AGENT_DESK_FILE_PATH", file);
        let said = output(command, OPEN_LIMIT)
            .await
            .map_err(|error| anyhow!("{failed}: {error}"))?;
        Ok(said == "background")
    }

    async fn open_terminal(&self, dir: &Path) -> anyhow::Result<()> {
        let command = if cfg!(windows) {
            // Start-Process in the script makes a visible window even when this app has none.
            let mut command = self.powershell(OPEN_TERMINAL, &["-NonInteractive"])?;
            command.env("AGENT_DESK_TERMINAL_DIR", dir);
            command
        } else if cfg!(target_os = "macos") {
            let mut command = Command::new("open");
            command.args(["-a", "Terminal"]).arg(dir);
            command
        } else {
            bail!("この環境では開けません");
        };
        output(command, OPEN_LIMIT)
            .await
            .map_err(|error| anyhow!("ターミナルを開けませんでした: {error}"))?;
        Ok(())
    }
}

/// `git` in `dir`, which only reads. A repository's own settings must not make it start a
/// program (`core.fsmonitor`), and it takes no lock another git command could meet.
async fn git(dir: &Path, arguments: &[&str]) -> anyhow::Result<String> {
    let mut command = Command::new("git");
    command
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false"])
        .args(arguments)
        .current_dir(dir);
    output(command, GIT_LIMIT).await
}

/// The current branch and the number of changed files (`{branch, changes}`), or None outside a
/// git repository.
pub async fn git_info(dir: &Path) -> Option<Value> {
    if !dir.is_absolute() {
        return None;
    }
    let (branch, status) = tokio::try_join!(
        git(dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
        git(dir, &["status", "--porcelain"]),
    )
    .ok()?;
    let changes = status.lines().filter(|line| !line.is_empty()).count();
    Some(json!({ "branch": branch, "changes": changes }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn requests_during_a_dialog_share_its_answer() {
        let picker = Arc::new(SharedPick::default());
        let dialogs = Arc::new(AtomicUsize::new(0));
        let (close, closed) = tokio::sync::oneshot::channel::<String>();
        let first = {
            let (picker, dialogs) = (picker.clone(), dialogs.clone());
            tokio::spawn(async move {
                picker
                    .pick(|| {
                        dialogs.fetch_add(1, Ordering::SeqCst);
                        async move { closed.await.ok() }
                    })
                    .await
            })
        };
        while dialogs.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        let second = {
            let (picker, dialogs) = (picker.clone(), dialogs.clone());
            tokio::spawn(async move {
                picker
                    .pick(|| {
                        dialogs.fetch_add(1, Ordering::SeqCst);
                        async { Some("second dialog".to_string()) }
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;
        close.send("chosen".into()).unwrap();
        assert_eq!(first.await.unwrap().as_deref(), Some("chosen"));
        assert_eq!(second.await.unwrap().as_deref(), Some("chosen"));
        assert_eq!(dialogs.load(Ordering::SeqCst), 1);
        // Once answered, the next request opens a dialog again.
        let again = picker.pick(|| async { Some("again".to_string()) }).await;
        assert_eq!(again.as_deref(), Some("again"));
    }
}
