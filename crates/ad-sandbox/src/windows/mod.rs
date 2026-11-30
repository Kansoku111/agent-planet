//! Windows: Codex's "unelevated" sandbox (a restricted token plus access
//! entries on the writable folders). It needs no administrator rights.

mod acl;
mod process;
mod token;

use std::ffi::{OsStr, c_void};
use std::io::PipeReader;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr;
use std::thread::JoinHandle;

use ad_core::CancellationToken;
use anyhow::{Result, anyhow};
use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{ERROR_OPERATION_ABORTED, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::Pipes::PeekNamedPipe;

use crate::grants::{Grant, GrantStore, RevokeReport};
use crate::launch::{Confinement, LaunchSpec};
use crate::roots::comparison_key;

fn to_wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

fn last_error(what: &str) -> anyhow::Error {
    anyhow!("{what} failed: {}", std::io::Error::last_os_error())
}

/// A SID allocated by Windows from its string form.
struct LocalSid(*mut c_void);

impl LocalSid {
    fn parse(text: &str) -> Result<Self> {
        let mut sid = ptr::null_mut();
        // SAFETY: a NUL-terminated string; the result is freed in Drop.
        if unsafe { ConvertStringSidToSidW(to_wide(text).as_ptr(), &mut sid) } == 0 {
            return Err(last_error("ConvertStringSidToSidW"));
        }
        Ok(Self(sid))
    }

    fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for LocalSid {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSidToSidW.
        unsafe { LocalFree(self.0) };
    }
}

/// A made-up account SID that stands for "may write below this folder". No
/// account has it; only tokens this crate creates carry it.
///
/// It is derived from the folder path, like the old app's sandbox, so a folder
/// gets one entry however often it is used. Being guessable grants nothing: a
/// process can only add restrictions to its own token, and a sandboxed process
/// cannot widen the list it already has.
fn capability_sid(purpose: &str, path: &Path) -> String {
    let key = comparison_key(path);
    let digest = Sha256::new()
        // The former name stays: another seed would add a second entry to every folder already
        // granted.
        .chain_update(b"agent-desk-pi sandbox\0")
        .chain_update(purpose)
        .chain_update(b"\0")
        .chain_update(key.as_os_str().as_encoded_bytes())
        .finalize();
    let part = |at: usize| {
        u32::from_le_bytes([digest[at], digest[at + 1], digest[at + 2], digest[at + 3]])
    };
    format!("S-1-5-21-{}-{}-{}-{}", part(0), part(4), part(8), part(12))
}

/// The capability of read-only tokens. Only their private temp folders grant it.
fn read_only_sid() -> String {
    capability_sid("read-only", Path::new(""))
}

/// Builds the token for a confined command, adding the access entries its
/// writable folders need. Blocking: adding an entry to a large folder tree
/// takes a while, the first time only.
fn confine(confinement: &Confinement, store: &GrantStore) -> Result<OwnedHandle> {
    let (roots, temp_dir) = match confinement {
        Confinement::Writable { roots, temp_dir } => (roots, temp_dir),
        Confinement::ReadOnly { scratch } => {
            let text = read_only_sid();
            let sid = LocalSid::parse(&text)?;
            if let Some(scratch) = scratch {
                store.grant(
                    &Grant {
                        path: scratch.clone(),
                        sid: text,
                    },
                    || acl::grant_write(scratch, sid.as_ptr()),
                )?;
            }
            return token::restricted_token(&[sid], true);
        }
    };
    // The token carries only this command's folders, so entries left on other
    // folders by earlier commands give it nothing.
    let mut sids = Vec::with_capacity(roots.len());
    for (index, root) in roots.iter().enumerate() {
        let text = capability_sid("write", root);
        let sid = LocalSid::parse(&text)?;
        store.grant(
            &Grant {
                path: root.clone(),
                sid: text.clone(),
            },
            || acl::grant_write(root, sid.as_ptr()),
        )?;
        // The private temp folder belongs to the working directory.
        if index == 0 {
            store.grant(
                &Grant {
                    path: temp_dir.clone(),
                    sid: text,
                },
                || acl::grant_write(temp_dir, sid.as_ptr()),
            )?;
        }
        sids.push(sid);
    }
    token::restricted_token(&sids, false)
}

pub(crate) struct Process(process::Child);

impl Process {
    pub(crate) fn wait(&self) -> Result<i32> {
        self.0.wait()
    }

    pub(crate) fn kill(&self) {
        self.0.kill();
    }

    pub(crate) fn release(&self) {
        self.0.release();
    }

    /// Whether nothing the command started is running any more.
    pub(crate) fn tree_exited(&self) -> bool {
        self.0.tree_exited()
    }
}

/// How much of the pipe's content can be read without waiting. Only for the thread that
/// reads it: while another thread waits in a read, this waits too.
pub(crate) fn bytes_waiting(pipe: &PipeReader) -> usize {
    let mut waiting = 0;
    // SAFETY: only asks about our own pipe; nothing is read.
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut waiting,
            std::ptr::null_mut(),
        )
    };
    // It fails at the pipe's end.
    if ok == 0 { 0 } else { waiting as usize }
}

/// Makes the read that `thread` waits in fail with an interruption. Does nothing when it is
/// not waiting in one.
pub(crate) fn interrupt_read(thread: &JoinHandle<()>) {
    // SAFETY: a thread of ours that has not been joined; its only synchronous I/O is the read.
    unsafe { CancelSynchronousIo(thread.as_raw_handle()) };
}

pub(crate) fn was_interrupted(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32)
}

/// Starts the command, unless `cancel` fired first. Blocking.
pub(crate) fn spawn(
    spec: &LaunchSpec,
    store: &GrantStore,
    cancel: &CancellationToken,
) -> Result<Option<(Process, PipeReader)>> {
    let token = spec
        .confinement
        .as_ref()
        .map(|confinement| confine(confinement, store))
        .transpose()?;
    // Checked after the folder permissions, which can take long.
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let program = PathBuf::from(&spec.argv[0]);
    let (child, output) =
        process::spawn(token.as_ref(), &program, &spec.argv, &spec.cwd, &spec.env)?;
    Ok(Some((Process(child), output)))
}

/// Starts a long-running program with its three streams piped to the host. Blocking.
pub(crate) fn spawn_process(
    spec: &LaunchSpec,
    store: &GrantStore,
) -> Result<(Process, process::Pipes)> {
    let token = spec
        .confinement
        .as_ref()
        .map(|confinement| confine(confinement, store))
        .transpose()?;
    let program = PathBuf::from(&spec.argv[0]);
    let (child, pipes) =
        process::spawn_piped(token.as_ref(), &program, &spec.argv, &spec.cwd, &spec.env)?;
    Ok((Process(child), pipes))
}

/// Removes every access entry recorded in `store`.
pub(crate) fn revoke_all(store: &GrantStore) -> Result<RevokeReport> {
    store.revoke_all(|grant| {
        let sid = LocalSid::parse(&grant.sid)?;
        acl::revoke(&grant.path, sid.as_ptr())
    })
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::env::Environment;

    /// A process unrelated to the command can get the pipe's writing end (see `Reader` in
    /// run.rs). Here the test holds one itself, which nothing in the command's tree has.
    #[tokio::test]
    async fn the_output_ends_with_the_command_even_while_the_pipe_is_held_open() {
        let cmd = std::env::var("ComSpec").unwrap();
        let env = Environment::for_command(std::env::vars_os(), &[]);
        for (command, kill_leftovers) in [
            ("exit 0", false),
            // A process left behind is stopped after the grace, then the pipe is read out.
            ("start /b ping -n 30 127.0.0.1", true),
        ] {
            let argv = [cmd.as_str(), "/d", "/c", command].map(String::from);
            let (child, _) =
                process::spawn(None, Path::new(&cmd), &argv, &std::env::temp_dir(), &env).unwrap();
            let (output, mut held) = std::io::pipe().unwrap();
            held.write_all(b"written in time").unwrap();
            let limits = crate::run::Limits {
                timeout: Duration::from_secs(30),
                max_output_bytes: 1000,
                kill_leftovers,
            };
            let started = Instant::now();
            let cancel = CancellationToken::new();
            let result = crate::run::follow(Process(child), output, limits, cancel, None)
                .await
                .unwrap();
            let took = started.elapsed();
            assert_eq!(result.output, "written in time", "{command}");
            assert_eq!(result.exit_code, Some(0), "{command}");
            if !kill_leftovers {
                // Not after the grace for a process that may still write.
                assert!(took < Duration::from_millis(900), "{took:?}");
            }
            // No reader is left waiting: the pipe's reading end is closed.
            assert!(held.write_all(b"x").is_err(), "{command}");
        }
    }

    #[test]
    fn nothing_starts_once_cancelled() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        // A program that does not exist: starting it would be an error.
        let spec = LaunchSpec {
            argv: vec![r"C:\no-such-shell.exe".into()],
            cwd: std::env::temp_dir(),
            env: Default::default(),
            confinement: None,
        };
        let store = GrantStore::new(std::env::temp_dir().join("ad-sandbox-unused-grants.json"));
        assert!(spawn(&spec, &store, &cancel).unwrap().is_none());
    }

    #[test]
    fn capability_sids_are_stable_and_distinct_per_folder() {
        let a = capability_sid("write", Path::new(r"C:\Work\App"));
        assert_eq!(a, capability_sid("write", Path::new(r"c:\work\app")));
        assert_ne!(a, capability_sid("write", Path::new(r"C:\Work\App2")));
        assert_ne!(a, read_only_sid());
        LocalSid::parse(&a).unwrap();
    }
}
