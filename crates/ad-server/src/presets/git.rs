//! Snapshots of a workspace before and after a worker's turn, for the diff its result shows
//! (the part of the old server/checkpoints.js that presets use; undoing changes went with
//! the checkpoint feature). They live in a git repository of the app's own per workspace;
//! the workspace, and any git repository of its own, is only read.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, bail};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;

use super::model::Baseline;

/// Larger files are left out of snapshots, and the diff says so.
const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(45);
/// A workspace too large to snapshot is skipped for a while instead of delaying every run.
const SKIP_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const METADATA_PREFIX: &str = "Agent Desk checkpoint v2\n";
const NO_METADATA: &str = "古い保存には対象外ファイルや保存失敗の情報がないため、安全に使用できません。新しい保存または別の基準を使ってください。";
const TOO_LARGE: &str = "フォルダ内のファイルが多すぎるため、変更を戻すための保存を省略しました。";
const NO_GIT: &str =
    "Git が見つからないため、変更を戻すための保存ができません。Git をインストールしてください。";

/// Dependencies, caches and OS files are never snapshotted.
const EXCLUDES: &str = "node_modules/\n.venv/\nvenv/\n__pycache__/\n.mypy_cache/\n.pytest_cache/\n.next/\n.nuxt/\n.turbo/\n.parcel-cache/\n.gradle/\nThumbs.db\ndesktop.ini\n.DS_Store\n~$*\n";
/// Bytes are stored as they are: the workspace's .gitattributes converts nothing.
const ATTRIBUTES: &str = "* -text -eol -filter -ident -working-tree-encoding\n";

/// The folder is too large to snapshot in time.
#[derive(Debug)]
pub struct TooLarge(pub String);

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TooLarge {}

/// What changed between two snapshots.
pub struct Diff {
    /// `{status, path}` of each file.
    pub files: Vec<Value>,
    pub patch: Vec<u8>,
    pub warning: Option<String>,
}

struct Repo {
    workspace: PathBuf,
    dir: PathBuf,
    empty_config: PathBuf,
}

pub struct Checkpoints {
    root: PathBuf,
    /// One piece of git work at a time per repository.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

fn key_of(path: &str) -> String {
    match cfg!(windows) {
        true => path.to_lowercase(),
        false => path.to_string(),
    }
}

/// The paths of a `-z` list.
fn names(output: &[u8]) -> Vec<String> {
    output
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect()
}

fn nul_joined(values: &[String]) -> Vec<u8> {
    let mut joined = Vec::new();
    for value in values {
        joined.extend_from_slice(value.as_bytes());
        joined.push(0);
    }
    joined
}

impl Repo {
    async fn git(&self, args: &[&str], input: Vec<u8>, literal: bool) -> anyhow::Result<Vec<u8>> {
        let mut command = tokio::process::Command::new("git");
        command
            .args(["-c", "safe.directory=*"])
            .args(args)
            // Started anywhere inside the work tree, git takes "." for that subfolder.
            .current_dir(&self.workspace);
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
            .env("GIT_WORK_TREE", &self.workspace)
            // The user's own git settings (hooks, signing, line endings) do not apply.
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &self.empty_config)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Agent Planet")
            .env("GIT_AUTHOR_EMAIL", "agent-desk@localhost")
            .env("GIT_COMMITTER_NAME", "Agent Planet")
            .env("GIT_COMMITTER_EMAIL", "agent-desk@localhost")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if literal {
            command.env("GIT_LITERAL_PATHSPECS", "1");
        }
        super::no_window(&mut command);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => bail!(NO_GIT),
            Err(error) => return Err(error).context("git を起動できません"),
        };
        let stdin = child.stdin.take();
        let work = async {
            // Written beside the reading: git may answer before it has read all of it, and
            // may exit without reading it, which its status then tells.
            let write = async {
                if let Some(mut stdin) = stdin {
                    let _ = stdin.write_all(&input).await;
                }
            };
            let (_, output) = tokio::join!(write, child.wait_with_output());
            output
        };
        let output = match tokio::time::timeout(TIMEOUT, work).await {
            Ok(output) => output.context("git の実行に失敗しました")?,
            Err(_) => return Err(TooLarge(TOO_LARGE.into()).into()),
        };
        if !output.status.success() {
            bail!(
                "git {} が失敗しました: {}",
                args.first().unwrap_or(&""),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(output.stdout)
    }

    async fn init(&self) -> anyhow::Result<()> {
        if !self.dir.join("HEAD").is_file() {
            self.git(&["init", "--quiet"], Vec::new(), false).await?;
        }
        let mut config = vec![
            ("core.autocrlf", "false"),
            ("core.untrackedCache", "true"),
            ("gc.autoDetach", "false"),
        ];
        if cfg!(windows) {
            config.extend([("core.longpaths", "true"), ("core.ignorecase", "true")]);
        }
        for (name, value) in config {
            self.git(&["config", name, value], Vec::new(), false)
                .await?;
        }
        let info = self.dir.join("info");
        tokio::fs::create_dir_all(&info).await?;
        tokio::fs::write(info.join("exclude"), EXCLUDES).await?;
        tokio::fs::write(info.join("attributes"), ATTRIBUTES).await?;
        let workspace = format!("{}\n", self.workspace.display());
        tokio::fs::write(self.dir.join("workspace.txt"), workspace).await?;
        Ok(())
    }

    /// New or changed files over the size limit, which snapshots leave out.
    async fn large_files(&self) -> anyhow::Result<Vec<String>> {
        let listed = self
            .git(
                &[
                    "ls-files",
                    "-z",
                    "--others",
                    "--modified",
                    "--exclude-standard",
                ],
                Vec::new(),
                false,
            )
            .await?;
        let files = names(&listed);
        let workspace = self.workspace.clone();
        let large = tokio::task::spawn_blocking(move || {
            files
                .into_iter()
                .filter(|file| {
                    std::fs::symlink_metadata(workspace.join(file))
                        .is_ok_and(|found| found.is_file() && found.len() > MAX_FILE_BYTES)
                })
                .collect()
        })
        .await?;
        Ok(large)
    }

    async fn add_all(&self, large: &[String]) -> anyhow::Result<()> {
        if !large.is_empty() {
            self.git(
                &[
                    "rm",
                    "--cached",
                    "--force",
                    "--quiet",
                    "--ignore-unmatch",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ],
                nul_joined(large),
                true,
            )
            .await?;
        }
        let mut pathspecs = vec![".".to_string()];
        pathspecs.extend(large.iter().map(|file| format!(":(exclude,literal){file}")));
        // An incomplete index must never become a baseline.
        self.git(
            &[
                "add",
                "--all",
                "--ignore-errors",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            nul_joined(&pathspecs),
            false,
        )
        .await?;
        Ok(())
    }

    async fn snapshot(&self, name: &str) -> anyhow::Result<Baseline> {
        let skip_file = self.dir.join("skip.json");
        let skip: Option<Value> = tokio::fs::read(&skip_file)
            .await
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        if let Some(skip) = skip {
            let at = skip["at"].as_u64().unwrap_or(0);
            if crate::tasks::model::now_ms().saturating_sub(at) < SKIP_MS {
                let reason = skip["reason"].as_str().unwrap_or(TOO_LARGE);
                return Err(TooLarge(reason.to_string()).into());
            }
        }
        // A snapshot cut off by a timeout or a crash leaves the index locked.
        let lock = self.dir.join("index.lock");
        let _ = tokio::fs::remove_file(&lock).await;
        let added = async {
            let large = self.large_files().await?;
            self.add_all(&large).await?;
            anyhow::Ok(large)
        };
        let mut large = match added.await {
            Ok(large) => large,
            Err(error) => {
                if error.downcast_ref::<TooLarge>().is_some() {
                    let skip = json!({ "at": crate::tasks::model::now_ms(), "reason": TOO_LARGE });
                    let _ = tokio::fs::write(&skip_file, skip.to_string()).await;
                    let _ = tokio::fs::remove_file(&lock).await;
                }
                return Err(error);
            }
        };
        let tree = self.git(&["write-tree"], Vec::new(), false).await?;
        let tree = String::from_utf8_lossy(&tree).trim().to_string();
        large.sort();
        large.dedup();
        // The list is part of the commit, so that nothing can part the two.
        let message = format!("{METADATA_PREFIX}{}\n", json!({ "omitted": large }));
        let commit = self
            .git(&["commit-tree", &tree], message.into_bytes(), false)
            .await?;
        let commit = String::from_utf8_lossy(&commit).trim().to_string();
        let reference = format!("refs/agent-desk/{name}");
        self.git(&["update-ref", &reference, &commit], Vec::new(), false)
            .await?;
        Ok(Baseline {
            commit,
            omitted: large,
        })
    }

    /// The files a snapshot says it left out.
    async fn omitted(&self, commit: &str) -> anyhow::Result<Vec<String>> {
        let message = self
            .git(&["show", "-s", "--format=%B", commit], Vec::new(), false)
            .await?;
        let message = String::from_utf8_lossy(&message).into_owned();
        let listed = message
            .strip_prefix(METADATA_PREFIX)
            .and_then(|rest| serde_json::from_str::<Value>(rest).ok())
            .and_then(|value| serde_json::from_value::<Vec<String>>(value["omitted"].clone()).ok());
        listed.context(NO_METADATA)
    }

    async fn diff(&self, from: &str, to: &str, omitted: &[String]) -> anyhow::Result<Diff> {
        let mut excluded: BTreeSet<String> = omitted.iter().cloned().collect();
        excluded.extend(self.omitted(from).await?);
        excluded.extend(self.omitted(to).await?);
        // An omitted file may since have become a file where its folder was.
        let changed = self
            .git(
                &[
                    "diff",
                    "--name-only",
                    "-z",
                    "--no-renames",
                    from,
                    to,
                    "--",
                    ".",
                ],
                Vec::new(),
                false,
            )
            .await?;
        let ancestors: Vec<String> = names(&changed)
            .into_iter()
            .filter(|file| {
                let folder = format!("{}/", key_of(file));
                excluded
                    .iter()
                    .any(|item| key_of(item).starts_with(&folder))
            })
            .collect();
        let magic = match cfg!(windows) {
            true => "exclude,icase,literal",
            false => "exclude,literal",
        };
        let mut scope = vec!["--".to_string(), ".".to_string()];
        let mut seen = BTreeSet::new();
        scope.extend(
            excluded
                .iter()
                .chain(&ancestors)
                .filter(|file| seen.insert((*file).clone()))
                .map(|file| format!(":({magic}){file}")),
        );
        let scope: Vec<&str> = scope.iter().map(String::as_str).collect();
        let mut args = vec!["diff", "--name-status", "-z", "--no-renames", from, to];
        args.extend(&scope);
        let listed = names(&self.git(&args, Vec::new(), false).await?);
        let files = listed
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| json!({ "status": pair[0], "path": pair[1] }))
            .collect();
        let mut args = vec![
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            from,
            to,
        ];
        args.extend(&scope);
        let patch = self.git(&args, Vec::new(), false).await?;
        let warning = (!excluded.is_empty()).then(|| {
            let list: Vec<&str> = excluded.iter().map(String::as_str).collect();
            format!(
                "保存対象外のため差分に含まれないファイル: {}",
                list.join(", ")
            )
        });
        Ok(Diff {
            files,
            patch,
            warning,
        })
    }
}

impl Checkpoints {
    /// `root` holds one repository per workspace.
    pub fn new(root: PathBuf) -> Checkpoints {
        Checkpoints {
            root,
            locks: Mutex::default(),
        }
    }

    async fn repo(
        &self,
        workspace: &str,
    ) -> anyhow::Result<(Repo, tokio::sync::OwnedMutexGuard<()>)> {
        let resolved = std::path::absolute(Path::new(workspace))?;
        // Else starting git there fails with an error that reads as if git were missing.
        if !resolved.is_dir() {
            bail!("作業フォルダが見つかりません: {workspace}");
        }
        let hash = Sha256::digest(key_of(&resolved.to_string_lossy()).as_bytes());
        let id: String = hash
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let lock = self
            .locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(id.clone())
            .or_default()
            .clone();
        let guard = lock.lock_owned().await;
        tokio::fs::create_dir_all(&self.root).await?;
        let empty_config = self.root.join("empty.gitconfig");
        if !empty_config.is_file() {
            tokio::fs::write(&empty_config, "").await?;
        }
        let repo = Repo {
            workspace: resolved,
            dir: self.root.join(id),
            empty_config,
        };
        repo.init().await?;
        Ok((repo, guard))
    }

    /// Records the workspace as it is now, kept under `name` (`<run>/before`).
    pub async fn snapshot(&self, workspace: &str, name: &str) -> anyhow::Result<Baseline> {
        let (repo, _one_at_a_time) = self.repo(workspace).await?;
        repo.snapshot(name).await
    }

    /// The additions, deletions and changes between two snapshots.
    pub async fn diff(
        &self,
        workspace: &str,
        from: &str,
        to: &str,
        omitted: &[String],
    ) -> anyhow::Result<Diff> {
        let (repo, _one_at_a_time) = self.repo(workspace).await?;
        repo.diff(from, to, omitted).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The workspace's own repository names a clean filter and an fsmonitor that leave a
    /// mark; snapshots run neither.
    #[tokio::test]
    async fn snapshots_start_nothing_the_folders_own_git_names() {
        let folder = std::env::temp_dir().join(format!("ad-preset-git-{}", uuid::Uuid::new_v4()));
        let work = folder.join("work");
        std::fs::create_dir_all(&work).unwrap();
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
        std::fs::write(work.join("a.txt"), "one\n").unwrap();
        std::fs::write(work.join(".gitattributes"), "* filter=mark\n").unwrap();
        assert!(git(&["add", "."]).unwrap());
        assert!(git(&["config", "filter.mark.clean", "echo ran >> marker.log; cat"]).unwrap());
        assert!(git(&["config", "filter.mark.process", "sh process.sh"]).unwrap());
        std::fs::write(work.join("process.sh"), "echo ran >> marker.log\n").unwrap();
        assert!(git(&["config", "core.fsmonitor", "sh process.sh"]).unwrap());
        let points = Checkpoints::new(folder.join("snapshots"));
        let work_path = work.to_string_lossy().into_owned();

        points.snapshot(&work_path, "r/before").await.unwrap();
        std::fs::write(work.join("a.txt"), "two\n").unwrap();
        points.snapshot(&work_path, "r/after").await.unwrap();
        assert!(!work.join("marker.log").exists());
        // The folder's repository is set as described: its own status starts them.
        git(&["status", "--porcelain"]).unwrap();
        assert!(work.join("marker.log").exists());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[tokio::test]
    async fn the_diff_shows_what_changed_and_leaves_the_folders_own_git_alone() {
        let folder = std::env::temp_dir().join(format!("ad-preset-git-{}", uuid::Uuid::new_v4()));
        let work = folder.join("work");
        std::fs::create_dir_all(work.join("node_modules")).unwrap();
        std::fs::write(work.join("a.txt"), "one\r\n").unwrap();
        std::fs::write(work.join("gone.txt"), "gone\n").unwrap();
        std::fs::write(work.join(".gitattributes"), "* text=auto eol=lf\n").unwrap();
        std::fs::write(work.join("node_modules").join("dep.js"), "x").unwrap();
        let points = Checkpoints::new(folder.join("snapshots"));
        let work_path = work.to_string_lossy().into_owned();

        let before = points.snapshot(&work_path, "r/before").await.unwrap();
        std::fs::write(work.join("a.txt"), "two\r\n").unwrap();
        std::fs::write(work.join("new.txt"), "new\n").unwrap();
        std::fs::remove_file(work.join("gone.txt")).unwrap();
        std::fs::write(work.join("node_modules").join("dep.js"), "y").unwrap();
        let after = points.snapshot(&work_path, "r/after").await.unwrap();

        let diff = points
            .diff(&work_path, &before.commit, &after.commit, &[])
            .await
            .unwrap();
        let listed: Vec<String> = diff
            .files
            .iter()
            .map(|file| {
                format!(
                    "{} {}",
                    file["status"].as_str().unwrap(),
                    file["path"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(listed, ["M a.txt", "D gone.txt", "A new.txt"]);
        // The bytes as they are, whatever the folder's attributes say.
        let patch = String::from_utf8_lossy(&diff.patch);
        assert!(patch.contains("-one\r\n+two\r\n"), "{patch:?}");
        assert!(diff.warning.is_none());
        assert!(!work.join(".git").exists());
        let _ = std::fs::remove_dir_all(&folder);
    }

    const STARTED_INSIDE: &str = "AD_TEST_SNAPSHOT_FOLDER";

    fn changed_after_a_snapshot(folder: &Path) {
        let work = folder.join("work");
        let points = Checkpoints::new(folder.join("snapshots"));
        let work_path = work.to_string_lossy().into_owned();
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let before = points.snapshot(&work_path, "r/before").await.unwrap();
            for file in ["a.txt", "src/s.txt", "target/built"] {
                std::fs::write(work.join(file), "two\n").unwrap();
            }
            let after = points.snapshot(&work_path, "r/after").await.unwrap();
            let diff = points
                .diff(&work_path, &before.commit, &after.commit, &[])
                .await
                .unwrap();
            let listed: Vec<&str> = diff
                .files
                .iter()
                .map(|file| file["path"].as_str().unwrap())
                .collect();
            assert_eq!(listed, ["a.txt", "src/s.txt"]);
        });
    }

    /// A restart starts the app from its checkout's target/release, and the checkout is a
    /// folder it works on. The test runs itself again, as only a process of its own can
    /// start in such a folder.
    #[test]
    fn a_snapshot_is_whole_when_the_app_runs_from_inside_the_folder() {
        if let Some(folder) = std::env::var_os(STARTED_INSIDE) {
            changed_after_a_snapshot(Path::new(&folder));
            return;
        }
        let (_, module) = module_path!().split_once("::").unwrap();
        let name =
            format!("{module}::a_snapshot_is_whole_when_the_app_runs_from_inside_the_folder");
        // An ignored folder made git refuse; any other one silently saved only its own files.
        for inside in ["target", "src"] {
            let folder =
                std::env::temp_dir().join(format!("ad-preset-cwd-{}", uuid::Uuid::new_v4()));
            let work = folder.join("work");
            for sub in ["src", "target"] {
                std::fs::create_dir_all(work.join(sub)).unwrap();
            }
            std::fs::write(work.join(".gitignore"), "/target/\n").unwrap();
            for file in ["a.txt", "src/s.txt", "target/built"] {
                std::fs::write(work.join(file), "one\n").unwrap();
            }
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name.as_str(), "--exact", "--nocapture"])
                .env(STARTED_INSIDE, &folder)
                .current_dir(work.join(inside))
                .output()
                .unwrap();
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let _ = std::fs::remove_dir_all(&folder);
            assert!(
                output.status.success() && said.contains("1 passed"),
                "from {inside}: {said}"
            );
        }
    }

    #[tokio::test]
    async fn a_folder_that_is_gone_is_named() {
        let folder = std::env::temp_dir().join(format!("ad-preset-gone-{}", uuid::Uuid::new_v4()));
        let points = Checkpoints::new(folder.join("snapshots"));
        let gone = folder.join("gone").to_string_lossy().into_owned();
        let Err(error) = points.snapshot(&gone, "r/before").await else {
            panic!("a folder that is gone was saved");
        };
        assert!(
            error
                .to_string()
                .starts_with("作業フォルダが見つかりません"),
            "{error:#}"
        );
        let _ = std::fs::remove_dir_all(&folder);
    }
}
