//! Linux (bubblewrap) and macOS (Seatbelt). When the sandbox tool is missing,
//! confined modes fail; they never run unconfined.

use std::io::PipeReader;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use ad_core::CancellationToken;
use anyhow::{Context, Result};

use crate::grants::{GrantStore, RevokeReport};
use crate::launch::{Confinement, LaunchSpec};

/// The sandbox program and its arguments for a confined command.
fn confined(
    confinement: &Confinement,
    cwd: &Path,
    argv: &[String],
) -> Result<(String, Vec<String>)> {
    let writable = match confinement {
        Confinement::ReadOnly { .. } => Vec::new(),
        Confinement::Writable { roots, temp_dir } => {
            roots.iter().chain(Some(temp_dir)).cloned().collect()
        }
    };
    if cfg!(target_os = "linux") {
        // Fixed locations only: a `bwrap` found through PATH could be a file
        // planted in the workspace.
        let bwrap = ["/usr/bin/bwrap", "/bin/bwrap"]
            .into_iter()
            .find(|path| Path::new(path).is_file())
            .context(
                "この Linux では bubblewrap（/usr/bin/bwrap）がないため、読み取り専用と作業フォルダ限定は\
                 使えません。コマンドは実行していません。bubblewrap を入れるか、全権限を選んでください",
            )?;
        let args = crate::confine::bwrap_args(&writable, &cwd.to_string_lossy(), argv);
        Ok((bwrap.into(), args))
    } else if cfg!(target_os = "macos") {
        let sandbox_exec = "/usr/bin/sandbox-exec";
        anyhow::ensure!(
            Path::new(sandbox_exec).is_file(),
            "sandbox-exec がないため、サンドボックスは使えません。コマンドは実行していません"
        );
        Ok((
            sandbox_exec.into(),
            crate::confine::seatbelt_args(&writable, argv),
        ))
    } else {
        anyhow::bail!(
            "この OS のサンドボックスには対応していません。コマンドは実行していません。\
             実行するには全権限を選んでください"
        )
    }
}

pub(crate) struct Process {
    child: Mutex<std::process::Child>,
    group: libc::pid_t,
    released: AtomicBool,
}

impl Process {
    /// Blocks until the shell exits, without reaping it: while the exited child
    /// is unreaped its id cannot be reused, so [`Process::kill`] stays safe.
    pub(crate) fn wait(&self) -> Result<i32> {
        loop {
            // SAFETY: zeroed is a valid siginfo_t for waitid to fill.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: waiting for our own child.
            let status = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.group as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if status == 0 {
                // SAFETY: waitid filled in a child status.
                let value = unsafe { info.si_status() };
                // A signal is reported the way shells report it.
                return Ok(if info.si_code == libc::CLD_EXITED {
                    value
                } else {
                    128 + value
                });
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error).context("waitid");
            }
        }
    }

    pub(crate) fn kill(&self) {
        // SAFETY: signalling our own process group; fails harmlessly if empty.
        unsafe { libc::kill(-self.group, libc::SIGKILL) };
    }

    pub(crate) fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
    }

    /// Never asked for here: the output pipe is close-on-exec, so no unrelated process
    /// gets it and its end can be waited for.
    pub(crate) fn tree_exited(&self) -> bool {
        false
    }
}

// What stops the reader before the pipe's end; unused while `tree_exited` is never true.
pub(crate) fn bytes_waiting(_pipe: &PipeReader) -> usize {
    0
}

pub(crate) fn interrupt_read(_thread: &std::thread::JoinHandle<()>) {}

pub(crate) fn was_interrupted(_error: &std::io::Error) -> bool {
    false
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.released.load(Ordering::SeqCst) {
            self.kill();
        }
        let _ = self
            .child
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .wait();
    }
}

/// Starts the command, unless `cancel` fired first. Blocking.
pub(crate) fn spawn(
    spec: &LaunchSpec,
    _store: &GrantStore,
    cancel: &CancellationToken,
) -> Result<Option<(Process, PipeReader)>> {
    let (program, args) = match &spec.confinement {
        Some(confinement) => confined(confinement, &spec.cwd, &spec.argv)?,
        None => (spec.argv[0].clone(), spec.argv[1..].to_vec()),
    };
    let (output, writer) = std::io::pipe().context("create the output pipe")?;
    let mut command = Command::new(&program);
    command
        .args(args)
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(spec.env.iter())
        .stdin(Stdio::null())
        .stdout(writer.try_clone().context("duplicate the output pipe")?)
        .stderr(writer);
    // A new session: its process group can be killed as a whole, and it has no
    // controlling terminal to inject input into.
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let child = command
        .spawn()
        .with_context(|| format!("シェルを起動できませんでした: {program}"))?;
    // Close our copies of the writing end so reading can reach EOF.
    drop(command);
    let group = child.id() as libc::pid_t;
    Ok(Some((
        Process {
            child: Mutex::new(child),
            group,
            released: AtomicBool::new(false),
        },
        output,
    )))
}

/// The host's ends of a long-running program's three pipes.
pub(crate) struct Pipes {
    pub(crate) stdin: std::io::PipeWriter,
    pub(crate) stdout: PipeReader,
    pub(crate) stderr: PipeReader,
}

/// Starts a long-running program with its three streams piped to the host. Blocking.
pub(crate) fn spawn_process(spec: &LaunchSpec, _store: &GrantStore) -> Result<(Process, Pipes)> {
    let (program, args) = match &spec.confinement {
        Some(confinement) => confined(confinement, &spec.cwd, &spec.argv)?,
        None => (spec.argv[0].clone(), spec.argv[1..].to_vec()),
    };
    let (stdin_read, stdin) = std::io::pipe().context("create the input pipe")?;
    let (stdout, stdout_write) = std::io::pipe().context("create the output pipe")?;
    let (stderr, stderr_write) = std::io::pipe().context("create the error pipe")?;
    let mut command = Command::new(&program);
    command
        .args(args)
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(spec.env.iter())
        .stdin(stdin_read)
        .stdout(stdout_write)
        .stderr(stderr_write);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .with_context(|| format!("起動できませんでした: {program}"))?;
    drop(command);
    let group = child.id() as libc::pid_t;
    let process = Process {
        child: Mutex::new(child),
        group,
        released: AtomicBool::new(false),
    };
    Ok((
        process,
        Pipes {
            stdin,
            stdout,
            stderr,
        },
    ))
}

/// Nothing is written to folders on these systems.
pub(crate) fn revoke_all(_store: &GrantStore) -> Result<RevokeReport> {
    Ok(RevokeReport::default())
}
