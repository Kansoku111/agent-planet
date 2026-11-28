//! The child process of a stdio server: its environment, how the command is
//! found, and how the whole process tree is stopped.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const STDERR_TAIL_BYTES: usize = 4 * 1024;
/// How long after the direct child exits the stdout pipe may stay open (held by
/// a grandchild) before the connection counts as lost.
const EXIT_EOF_GRACE: Duration = Duration::from_secs(5);

/// Whether a variable name looks like it holds a credential.
pub(crate) fn is_credential_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ["KEY", "PASSWORD", "SECRET", "TOKEN"]
        .iter()
        .any(|part| upper.contains(part))
}

/// The parent environment without credential-shaped variables (the rule the old
/// app used), then the server's configured entries. API keys of the model
/// providers must not leak into third-party servers implicitly; a server that
/// needs one gets it through its own `env`.
pub(crate) fn child_environment(
    parent: impl IntoIterator<Item = (OsString, OsString)>,
    extra: &BTreeMap<String, String>,
) -> Vec<(OsString, OsString)> {
    let overridden = |name: &str| {
        extra.keys().any(|key| {
            if cfg!(windows) {
                key.eq_ignore_ascii_case(name)
            } else {
                key == name
            }
        })
    };
    let mut env: Vec<(OsString, OsString)> = parent
        .into_iter()
        .filter(|(name, _)| {
            let name = name.to_string_lossy();
            !is_credential_name(&name)
                && !name.to_ascii_uppercase().starts_with("DSH_")
                && !overridden(&name)
        })
        .collect();
    env.extend(extra.iter().map(|(k, v)| (k.into(), v.into())));
    env
}

#[cfg_attr(not(windows), allow(dead_code))]
fn env_value<'a>(env: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsString> {
    env.iter()
        .rev()
        .find(|(key, _)| key.to_string_lossy().eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// Windows only starts `.exe` files by bare name, while `npx`, `npm`, `uvx`
/// shims and most MCP launchers are `.cmd` files. Resolves the command against
/// the child's PATH and PATHEXT. Rust's `Command` then runs batch files through
/// cmd.exe with safe argument escaping.
///
/// Unlike cmd.exe (and the old app's SDK) the working directory is not
/// searched: it is the task's workspace, whose files must not be able to hijack
/// a command name such as `npx`.
#[cfg(windows)]
pub(crate) fn resolve_program(
    command: &str,
    env: &[(OsString, OsString)],
    cwd: Option<&Path>,
) -> Result<PathBuf, String> {
    const RUNNABLE: [&str; 4] = ["com", "exe", "bat", "cmd"];
    let pathext = env_value(env, "PATHEXT")
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
    let extensions: Vec<String> = pathext
        .split(';')
        .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|ext| RUNNABLE.contains(&ext.as_str()))
        .collect();
    let has_runnable_extension = Path::new(command)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| RUNNABLE.iter().any(|r| r.eq_ignore_ascii_case(ext)));
    // npm installs an extensionless shell script next to `name.cmd`, so a name
    // without a runnable extension must never match the bare file.
    let candidates = |base: PathBuf| -> Option<PathBuf> {
        if has_runnable_extension {
            return base.is_file().then_some(base);
        }
        extensions.iter().find_map(|ext| {
            let mut path = base.clone().into_os_string();
            path.push(".");
            path.push(ext);
            let path = PathBuf::from(path);
            path.is_file().then_some(path)
        })
    };

    if command.contains(['/', '\\']) || Path::new(command).is_absolute() {
        let path = PathBuf::from(command.replace('/', "\\"));
        let path = match cwd {
            Some(cwd) if path.is_relative() => cwd.join(path),
            _ => path,
        };
        return candidates(path.clone())
            .or_else(|| path.is_file().then_some(path))
            .ok_or_else(|| format!("command not found: {command}"));
    }
    let path = env_value(env, "PATH").cloned().unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| candidates(dir.join(command)))
        .ok_or_else(|| format!("command not found on PATH: {command}"))
}

#[cfg(not(windows))]
pub(crate) fn resolve_program(
    command: &str,
    _env: &[(OsString, OsString)],
    _cwd: Option<&Path>,
) -> Result<PathBuf, String> {
    Ok(PathBuf::from(command))
}

/// The last bytes a server wrote to stderr, for diagnostics.
#[derive(Clone, Default)]
pub(crate) struct StderrTail(Arc<Mutex<VecDeque<u8>>>);

impl StderrTail {
    fn push(&self, bytes: &[u8]) {
        let mut tail = self.0.lock().unwrap_or_else(|e| e.into_inner());
        tail.extend(bytes);
        let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
        tail.drain(..excess);
    }

    pub(crate) fn text(&self) -> String {
        let mut tail = self.0.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(tail.make_contiguous())
            .trim()
            .to_string()
    }
}

// The pipe has to be drained even if nobody reads the text, or a chatty server
// blocks once the pipe buffer is full. Nothing is logged: servers may print
// credentials.
async fn drain_stderr(mut stderr: impl AsyncRead + Unpin, tail: StderrTail) {
    let mut buffer = [0u8; 4096];
    while let Ok(read @ 1..) = stderr.read(&mut buffer).await {
        tail.push(&buffer[..read]);
    }
}

/// A running server process. A task owns the OS handle; dropping this value
/// kills the whole tree.
pub(crate) struct ServerProcess {
    /// Cancel to kill the tree.
    kill: CancellationToken,
    /// Cancelled when the direct child has exited.
    exited: CancellationToken,
    status: Arc<Mutex<Option<String>>>,
    owner: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    pub(crate) stderr: StderrTail,
}

impl ServerProcess {
    /// Spawns the server. `lost` is cancelled if the process dies while its
    /// stdout stays open.
    pub(crate) fn spawn(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: Option<&Path>,
        lost: CancellationToken,
    ) -> Result<(Self, ChildStdout, ChildStdin), String> {
        let env = child_environment(std::env::vars_os(), env);
        if let Some(dir) = cwd
            && !dir.is_dir()
        {
            return Err(format!(
                "working directory does not exist: {}",
                dir.display()
            ));
        }
        let program = resolve_program(command, &env, cwd)?;
        let mut cmd = Command::new(&program);
        cmd.args(args)
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let mut cmd = CommandWrap::from(cmd);
        // On Windows the job also kills the tree if Agent Desk itself dies.
        cmd.wrap(KillOnDrop);
        #[cfg(windows)]
        {
            use windows::Win32::System::Threading::CREATE_NO_WINDOW;
            cmd.wrap(process_wrap::tokio::CreationFlags(CREATE_NO_WINDOW));
            cmd.wrap(process_wrap::tokio::JobObject);
        }
        #[cfg(unix)]
        cmd.wrap(process_wrap::tokio::ProcessGroup::leader());

        let mut child = cmd
            .spawn()
            .map_err(|error| format!("cannot start `{command}`: {error}"))?;
        let stdin = child.stdin().take().ok_or("stdin is not piped")?;
        let stdout = child.stdout().take().ok_or("stdout is not piped")?;
        let stderr = StderrTail::default();
        let stderr_reader = child
            .stderr()
            .take()
            .map(|pipe| tokio::spawn(drain_stderr(pipe, stderr.clone())));

        let kill = CancellationToken::new();
        let exited = CancellationToken::new();
        let status = Arc::new(Mutex::new(None));
        let owner = tokio::spawn(own(
            child,
            kill.clone(),
            exited.clone(),
            status.clone(),
            lost,
        ));
        let process = ServerProcess {
            kill,
            exited,
            status,
            owner: Some(owner),
            stderr_reader,
            stderr,
        };
        Ok((process, stdout, stdin))
    }

    /// How the direct child ended, if it has.
    pub(crate) fn exit_status(&self) -> Option<String> {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Waits up to `grace` for the child to leave on its own (its stdin should
    /// already be closed), then kills whatever is left of the tree.
    pub(crate) async fn stop(&mut self, grace: Duration) {
        let _ = tokio::time::timeout(grace, self.exited.cancelled()).await;
        self.kill.cancel();
        if let Some(owner) = self.owner.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), owner).await;
        }
        if let Some(reader) = self.stderr_reader.take() {
            let abort = reader.abort_handle();
            if tokio::time::timeout(Duration::from_millis(500), reader)
                .await
                .is_err()
            {
                abort.abort();
            }
        }
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        self.kill.cancel();
    }
}

async fn own(
    mut child: Box<dyn ChildWrapper>,
    kill: CancellationToken,
    exited: CancellationToken,
    status: Arc<Mutex<Option<String>>>,
    lost: CancellationToken,
) {
    // `inner_mut` waits for the direct child only; the wrapper would wait for
    // every process in the job.
    let ended = tokio::select! {
        ended = child.inner_mut().wait() => Some(ended),
        _ = kill.cancelled() => None,
    };
    if let Some(ended) = ended {
        let text = match ended {
            Ok(code) => code.to_string(),
            Err(error) => error.to_string(),
        };
        *status.lock().unwrap_or_else(|e| e.into_inner()) = Some(text);
        exited.cancel();
        tokio::select! {
            _ = kill.cancelled() => {}
            _ = tokio::time::sleep(EXIT_EOF_GRACE) => {
                lost.cancel();
                kill.cancelled().await;
            }
        }
    }
    // Also reaps grandchildren that outlived the launcher.
    if let Err(error) = child.start_kill() {
        tracing::debug!("killing MCP server process: {error}");
    }
    let _ = child.wait().await;
    exited.cancel();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_shaped_parent_variables_are_not_inherited() {
        let parent = [
            ("PATH", "p"),
            ("OPENAI_API_KEY", "k"),
            ("github_token", "t"),
            ("DB_PASSWORD", "w"),
            ("CLIENT_SECRET", "s"),
            ("DSH_HOME", "d"),
            ("HOME", "h"),
        ]
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let extra = BTreeMap::from([("MY_TOKEN".to_string(), "explicit".to_string())]);
        let names: Vec<String> = child_environment(parent, &extra)
            .into_iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["PATH", "HOME", "MY_TOKEN"]);
    }

    #[cfg(windows)]
    #[test]
    fn resolves_batch_shims_and_ignores_the_workspace() {
        let root = std::env::temp_dir().join(format!("ad-mcp-resolve-{}", std::process::id()));
        let bin = root.join("bin dir");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        // What npm installs: a POSIX script without extension next to the shim.
        for file in [
            bin.join("tool"),
            bin.join("tool.cmd"),
            bin.join("tool.ps1"),
        ] {
            std::fs::write(file, "").unwrap();
        }
        std::fs::write(workspace.join("planted.cmd"), "").unwrap();
        let env = vec![
            (OsString::from("Path"), bin.clone().into_os_string()),
            (
                OsString::from("PATHEXT"),
                OsString::from(".COM;.EXE;.BAT;.CMD;.JS"),
            ),
        ];
        let cwd = Some(workspace.as_path());
        let found = resolve_program("tool", &env, cwd).unwrap();
        assert_eq!(found, bin.join("tool.cmd"));
        assert_eq!(
            resolve_program("tool.cmd", &env, cwd).unwrap(),
            bin.join("tool.cmd")
        );
        assert!(resolve_program("planted", &env, cwd).is_err());
        assert!(resolve_program("missing", &env, cwd).is_err());
        // An explicit relative path is resolved against the working directory.
        assert_eq!(
            resolve_program("./planted", &env, cwd).unwrap(),
            workspace.join(".\\planted.cmd")
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
