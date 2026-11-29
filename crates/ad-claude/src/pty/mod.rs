//! A program running in a pseudo terminal. The manager only sees these traits,
//! so tests drive it with a scripted process.
//!
//! Only Windows (ConPTY) is implemented. The pseudo console is created without
//! flags, as node-pty did for the old app, so Claude Code sees the same
//! terminal it saw there.

mod command_line;
#[cfg(windows)]
mod conpty;

use std::ffi::OsString;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

pub use command_line::{command_line, environment_block};

/// What to start and in which terminal.
#[derive(Debug, Clone)]
pub struct PtyCommand {
    /// The full path of the program.
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// The whole environment of the child; nothing is inherited besides.
    pub env: Vec<(OsString, OsString)>,
    pub cols: u16,
    pub rows: u16,
}

/// Receives what the program writes. Called from the PTY's own threads, one call
/// at a time and in order; `exited` is the last call and comes after the output
/// the program wrote.
pub trait PtySink: Send + 'static {
    fn data(&mut self, bytes: &[u8]);
    fn exited(&mut self, code: i32);
}

pub trait PtyProcess: Send + Sync {
    fn pid(&self) -> u32;
    /// Queues input; never blocks. Fails once the program can no longer read.
    fn write(&self, bytes: &[u8]) -> io::Result<()>;
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()>;
    /// Closes the terminal, which ends the programs attached to it, and ends
    /// the program by force if it stays. Returns at once; `exited` follows.
    fn kill(&self);
}

pub trait PtySpawner: Send + Sync {
    fn spawn(&self, command: PtyCommand, sink: Box<dyn PtySink>)
    -> io::Result<Arc<dyn PtyProcess>>;
}

/// The operating system's pseudo terminal.
#[derive(Debug, Clone, Copy, Default)]
pub struct NativePty;

impl PtySpawner for NativePty {
    #[cfg(windows)]
    fn spawn(
        &self,
        command: PtyCommand,
        sink: Box<dyn PtySink>,
    ) -> io::Result<Arc<dyn PtyProcess>> {
        conpty::spawn(command, sink)
    }

    #[cfg(not(windows))]
    fn spawn(
        &self,
        _command: PtyCommand,
        _sink: Box<dyn PtySink>,
    ) -> io::Result<Arc<dyn PtyProcess>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "この OS の端末にはまだ対応していません（Windows のみ）",
        ))
    }
}
