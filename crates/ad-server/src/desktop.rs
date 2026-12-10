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
            ad_core::fs::write_atomic(&path, text.as_bytes(), ad_core::fs::FileAccess::Inherited)
                .with_context(|| format!("{} を書き込めません", path.display()))?;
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
/// program (`core.fsmonitor`), and it takes no lock another git command could meet. Clean and
/// process filters (`filter.<name>.clean` with a `.gitattributes` line) cannot be turned off by
/// a setting: only commands that read no file of the work tree are run this way (see
/// [`git_info`]).
async fn git(dir: &Path, arguments: &[&str]) -> anyhow::Result<String> {
    let mut command = Command::new("git");
    command
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false"])
        .args(arguments)
        .current_dir(dir);
    output(command, GIT_LIMIT).await
}

/// Changed files whose bytes are compared with the index; past this many, all count.
const COMPARED_MAX: usize = 200;

/// The current branch and the number of changed files (`{branch, changes}`), or None outside a
/// git repository.
///
/// Not `git status`: the folder is one an agent in the sandbox can write, `.git` included, and
/// status runs the repository's clean filters on files whose times changed, outside the
/// sandbox. The count is put together as status would show it, from commands that read no file
/// through a filter: changes staged (index against HEAD) and untracked files and folders in the
/// repository itself, and changes in the work tree with a git directory of our own (see
/// [`Apart`]). Like status they cover the whole repository, so they run at its top even when
/// `dir` is a folder inside it.
pub async fn git_info(dir: &Path) -> Option<Value> {
    if !dir.is_absolute() {
        return None;
    }
    let head = git(
        dir,
        &[
            "rev-parse",
            "--show-toplevel",
            "--show-object-format",
            "--git-path",
            "index",
            "--abbrev-ref",
            "HEAD",
        ],
    )
    .await
    .ok()?;
    let [top, format, index, branch] = head.lines().collect::<Vec<_>>()[..] else {
        return None;
    };
    let (top, index) = (Path::new(top), dir.join(index));
    let (staged, untracked) = tokio::try_join!(
        git(
            top,
            &["diff-index", "--cached", "-M", "--name-only", "-z", "HEAD"]
        ),
        git(
            top,
            &[
                "ls-files",
                "--others",
                "--exclude-standard",
                "--directory",
                "--no-empty-directory",
                "-z"
            ],
        ),
    )
    .ok()?;
    let worktree = Apart::new(top, &index, format == "sha256").await.ok()?;
    let mut changed: std::collections::BTreeSet<String> = names(&staged).collect();
    changed.extend(names(&untracked));
    changed.extend(worktree.changes().await.ok()?);
    Some(json!({ "branch": branch, "changes": changed.len() }))
}

fn names(listed: &str) -> impl Iterator<Item = String> + '_ {
    listed
        .split('\0')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// The work tree and index of a repository seen through a git directory of the app's own,
/// removed when dropped.
///
/// `diff-files` reads no file whose times and size match the index, but it does read one
/// written in the same instant as the index ("racily clean"), and reads it through the clean
/// filters; an agent can bring that about on purpose. Its own config names no filter, and its
/// `info/attributes`, which outranks every `.gitattributes`, turns every conversion off, so
/// nothing the repository says can start a program. The few settings that change how the work
/// tree is compared are carried over, values only.
struct Apart {
    dir: PathBuf,
    top: PathBuf,
    index: PathBuf,
    settings: Vec<String>,
}

impl Apart {
    async fn new(top: &Path, index: &Path, sha256: bool) -> anyhow::Result<Self> {
        let dir = std::env::temp_dir().join(format!("agent-planet-git-{}", uuid::Uuid::new_v4()));
        let apart = Self {
            dir,
            top: top.to_path_buf(),
            index: index.to_path_buf(),
            settings: compared_settings(top).await,
        };
        for folder in ["info", "objects", "refs"] {
            tokio::fs::create_dir_all(apart.dir.join(folder)).await?;
        }
        tokio::fs::write(apart.dir.join("HEAD"), "ref: refs/heads/none\n").await?;
        let config = if sha256 {
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n"
        } else {
            "[core]\n\trepositoryformatversion = 0\n"
        };
        tokio::fs::write(apart.dir.join("config"), config).await?;
        tokio::fs::write(apart.dir.join("global"), "").await?;
        tokio::fs::write(
            apart.dir.join("info").join("attributes"),
            "* -text -eol -filter -ident -working-tree-encoding\n",
        )
        .await?;
        Ok(apart)
    }

    async fn git(&self, arguments: &[&str]) -> anyhow::Result<String> {
        let mut command = Command::new("git");
        command
            .args(["--no-optional-locks", "-c", "core.fsmonitor=false"])
            .args(self.settings.iter().flat_map(|setting| ["-c", setting]))
            .args(arguments)
            .current_dir(&self.top);
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                command.env_remove(&name);
            }
        }
        command
            .env("GIT_DIR", &self.dir)
            .env("GIT_WORK_TREE", &self.top)
            .env("GIT_INDEX_FILE", &self.index)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.dir.join("global"));
        output(command, GIT_LIMIT).await
    }

    /// The files changed in the work tree, less those changed in their times only:
    /// `diff-files` lists a file by its times and size, and one whose bytes are those of the
    /// index is unchanged, as status would find. A submodule counts when its commit moved;
    /// what is changed inside it is not looked at, since that would run git in it.
    async fn changes(&self) -> anyhow::Result<Vec<String>> {
        let raw = self
            .git(&["diff-files", "--ignore-submodules=dirty", "-z"])
            .await?;
        // `:<mode> <mode> <index hash> <0…> <status>\0<path>\0`
        let mut fields = raw.split('\0');
        let mut listed = Vec::new();
        while let (Some(head), Some(path)) = (fields.next(), fields.next()) {
            let parts: Vec<&str> = head.trim_start_matches(':').split(' ').collect();
            let regular = parts.len() == 5
                && parts[4] == "M"
                && parts[0] == parts[1]
                && matches!(parts[0], "100644" | "100755");
            listed.push((path.to_string(), regular.then(|| parts[2].to_string())));
        }
        let compared: Vec<&str> = listed
            .iter()
            .filter(|(_, hash)| hash.is_some())
            .map(|(path, _)| path.as_str())
            .collect();
        let mut same = std::collections::HashSet::new();
        if !compared.is_empty() && compared.len() <= COMPARED_MAX {
            let mut arguments = vec!["hash-object", "--no-filters", "--"];
            arguments.extend(&compared);
            let hashes = self.git(&arguments).await?;
            for (path, hash) in compared.iter().zip(hashes.lines()) {
                let index = listed.iter().find(|(name, _)| name == path);
                if index.is_some_and(|(_, known)| known.as_deref() == Some(hash.trim())) {
                    same.insert(path.to_string());
                }
            }
        }
        Ok(listed
            .into_iter()
            .map(|(path, _)| path)
            .filter(|path| !same.contains(path))
            .collect())
    }
}

impl Drop for Apart {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The repository's settings that decide how a file is compared with the index, as `-c`
/// arguments. Only plain words are taken over.
async fn compared_settings(top: &Path) -> Vec<String> {
    let mut settings = Vec::new();
    if cfg!(windows) {
        settings.push("core.longpaths=true".to_string());
    }
    // Exits with 1 when none is set.
    let Ok(listed) = git(
        top,
        &[
            "config",
            "-z",
            "--get-regexp",
            r"^core\.(filemode|symlinks|ignorecase|trustctime|checkstat)$",
        ],
    )
    .await
    else {
        return settings;
    };
    for entry in names(&listed) {
        if let Some((name, value)) = entry.split_once('\n')
            && !value.is_empty()
            && value.chars().all(|c| c.is_ascii_alphanumeric())
        {
            settings.push(format!("{name}={value}"));
        }
    }
    settings
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A repository an agent prepared: a clean filter that leaves a mark, every index entry
    /// "racily clean" (the index older than the files) so that git would read each file
    /// through the filter, and a file changed in its times only.
    #[tokio::test]
    async fn counting_changes_starts_no_filter_of_the_repository() {
        let folder = std::env::temp_dir().join(format!("ad-git-info-{}", uuid::Uuid::new_v4()));
        let top = folder.join("repository");
        std::fs::create_dir_all(top.join("sub")).unwrap();
        std::fs::write(folder.join("global"), "").unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .current_dir(&top)
                .env("GIT_CONFIG_GLOBAL", folder.join("global"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .map(|output| output.status.success())
        };
        // Without git there is nothing to check.
        if !matches!(
            git(&["init", "--quiet", "--initial-branch=trunk"]),
            Ok(true)
        ) {
            let _ = std::fs::remove_dir_all(&folder);
            return;
        }
        for (name, text) in [
            ("a.txt", "a\n"),
            ("same.txt", "same\n"),
            ("sub/c.txt", "c\n"),
            (".gitattributes", "* filter=mark\n"),
        ] {
            std::fs::write(top.join(name), text).unwrap();
        }
        assert!(git(&["add", "."]).unwrap());
        assert!(git(&["commit", "--quiet", "-m", "first"]).unwrap());
        std::fs::write(top.join("staged.txt"), "staged\n").unwrap();
        assert!(git(&["add", "staged.txt"]).unwrap());
        assert!(git(&["config", "filter.mark.clean", "echo ran >> marker.log; cat"]).unwrap());
        std::fs::write(top.join("a.txt"), "changed\n").unwrap();
        std::fs::write(top.join("new.txt"), "new\n").unwrap();
        let touched = std::time::SystemTime::now() + Duration::from_secs(3600);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(top.join("same.txt"));
        file.unwrap().set_modified(touched).unwrap();
        let index = std::fs::OpenOptions::new()
            .write(true)
            .open(top.join(".git/index"));
        let long_ago = std::time::UNIX_EPOCH + Duration::from_secs(1);
        index.unwrap().set_modified(long_ago).unwrap();

        let expected = json!({ "branch": "trunk", "changes": 3 });
        assert_eq!(git_info(&top).await, Some(expected.clone()));
        assert_eq!(git_info(&top.join("sub")).await, Some(expected));
        assert!(!top.join("marker.log").exists());
        // The repository is set as described: status starts the filter.
        git(&["-c", "core.fsmonitor=false", "status", "--porcelain"]).unwrap();
        assert!(top.join("marker.log").exists());
        let _ = std::fs::remove_dir_all(&folder);
    }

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
