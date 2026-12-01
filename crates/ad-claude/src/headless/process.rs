//! `claude -p` over pipes. Its input is written and its output read on tasks of their own:
//! a long prompt must not wait for output that nobody reads, nor the other way round.

use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::launch::{self, Env};

/// How much of what it wrote to stderr is kept for an error message.
const STDERR_TAIL: usize = 4000;

pub(crate) struct Process {
    pub child: Child,
    /// Lines for stdin; dropping it closes stdin.
    pub input: Option<mpsc::UnboundedSender<String>>,
    /// Lines of stdout; closed at its end.
    pub output: mpsc::UnboundedReceiver<Vec<u8>>,
    errors: Arc<Mutex<Vec<u8>>>,
    errors_read: JoinHandle<()>,
}

impl Process {
    pub fn spawn(command: launch::Command, cwd: &Path, env: Env) -> std::io::Result<Process> {
        let mut spawned = Command::new(&command.program);
        spawned
            .args(&command.args)
            .current_dir(cwd)
            .env_clear()
            .envs(env.into_entries())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        no_window(&mut spawned);
        let mut child = spawned.spawn()?;
        let missing = || std::io::Error::other("no pipe to the process");
        let mut stdin = child.stdin.take().ok_or_else(missing)?;
        let stdout = child.stdout.take().ok_or_else(missing)?;
        let mut stderr = child.stderr.take().ok_or_else(missing)?;

        let (input, mut queued) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = queued.recv().await {
                // A process that ended takes no more; its exit says what happened.
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });
        let (lines, output) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                match reader.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if lines.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let errors = Arc::new(Mutex::new(Vec::new()));
        let tail = errors.clone();
        let errors_read = tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            while let Ok(count @ 1..) = stderr.read(&mut chunk).await {
                let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
                tail.extend_from_slice(&chunk[..count]);
                let over = tail.len().saturating_sub(STDERR_TAIL);
                tail.drain(..over);
            }
        });
        Ok(Process {
            child,
            input: Some(input),
            output,
            errors,
            errors_read,
        })
    }

    /// The end of what it wrote to stderr, once that is read (a program it started may keep
    /// stderr open: not waited for long).
    pub async fn stderr(&mut self) -> String {
        let _ =
            tokio::time::timeout(std::time::Duration::from_secs(1), &mut self.errors_read).await;
        let tail = self.errors.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&tail).into_owned()
    }

    /// Ends the process and, on Windows, what it started: an npm `.cmd` shim runs Claude
    /// Code under cmd.exe, and its commands would go on.
    pub fn kill_tree(&mut self) {
        if cfg!(windows)
            && let Some(pid) = self.child.id()
        {
            let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
            let mut taskkill = Command::new(Path::new(&windows).join(r"System32\taskkill.exe"));
            taskkill
                .args(["/pid", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            no_window(&mut taskkill);
            if taskkill.spawn().is_ok() {
                return;
            }
        }
        let _ = self.child.start_kill();
    }
}

/// No console window flashes up from an app without one.
pub(crate) fn no_window(command: &mut Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}
