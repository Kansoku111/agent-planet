//! Following one started command: output, timeout, cancellation and exit.

use std::io::{PipeReader, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use ad_core::{CancellationToken, CommandResult};
use anyhow::{Context, Result};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::output::{TailBuffer, Utf8Decoder};
use crate::platform::{self, Process};

/// How long output is still read after the shell exits. A background process
/// that inherited the pipe would otherwise keep the call open.
const DRAIN_GRACE: Duration = Duration::from_secs(1);
/// How long to wait for a killed process tree to disappear.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// How often, once the shell has exited, it is checked whether its tree is gone.
const TREE_CHECK: Duration = Duration::from_millis(20);
/// How long the reader gets after leftovers were killed.
const LAST_READ: Duration = Duration::from_millis(500);

pub(crate) struct Limits {
    pub(crate) timeout: Duration,
    pub(crate) max_output_bytes: usize,
    /// Whether anything still running when the command ends is killed.
    pub(crate) kill_leftovers: bool,
}

pub(crate) type OnOutput = Box<dyn Fn(&str) + Send + Sync>;

/// Kills the process tree if the caller drops the future mid-run.
struct KillOnDrop {
    process: Arc<Process>,
    armed: bool,
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.process.kill();
        }
    }
}

/// Dedicated threads rather than the runtime's blocking pool: both can block for
/// as long as a background process lives, and must not delay runtime shutdown.
fn thread(name: &str, body: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(body)
        .with_context(|| format!("start the {name} thread"))
}

/// The thread that reads the output pipe.
///
/// It normally ends at the pipe's end. On Windows that end can be held back by a process that
/// has nothing to do with the command: the writing end must be inheritable while the command
/// starts (the list of handles a child takes allows no other kind), so a process started at
/// that moment without such a list, as `std::process::Command` starts them, gets a copy and
/// keeps it as long as it lives. So once the command's whole tree is gone, the reader is told
/// to take what the pipe holds and stop.
struct Reader {
    thread: JoinHandle<()>,
    finishing: Arc<AtomicBool>,
}

impl Reader {
    fn start(pipe: PipeReader, chunks: mpsc::Sender<Vec<u8>>) -> Result<Self> {
        let finishing = Arc::new(AtomicBool::new(false));
        let flag = finishing.clone();
        let thread = thread("sandbox-output", move || read_into(pipe, chunks, &flag))?;
        Ok(Self { thread, finishing })
    }

    /// Everything that could write is gone. To be repeated until the output ends: the
    /// interrupt only reaches a read that is already waiting.
    fn finish(&self) {
        self.finishing.store(true, Ordering::SeqCst);
        platform::interrupt_read(&self.thread);
    }
}

fn read_into(mut pipe: PipeReader, chunks: mpsc::Sender<Vec<u8>>, finishing: &AtomicBool) {
    let mut buffer = [0u8; 8192];
    loop {
        // When finishing, only what the pipe holds already: that is read without waiting.
        if finishing.load(Ordering::SeqCst) && platform::bytes_waiting(&pipe) == 0 {
            break;
        }
        match pipe.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if chunks.blocking_send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) if platform::was_interrupted(&error) => {}
            Err(_) => break,
        }
    }
    // Before the channel closes, so that complete output means a closed pipe.
    drop(pipe);
}

struct Collector {
    decoder: Utf8Decoder,
    tail: TailBuffer,
    on_output: Option<OnOutput>,
}

impl Collector {
    fn push(&mut self, chunk: &[u8]) {
        let text = self.decoder.push(chunk);
        self.emit(&text);
    }

    fn emit(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(on_output) = &self.on_output {
            on_output(text);
        }
        self.tail.push(text);
    }

    fn finish(mut self) -> (String, bool) {
        let rest = self.decoder.finish();
        self.emit(&rest);
        self.tail.finish()
    }
}

pub(crate) async fn follow(
    process: Process,
    output: PipeReader,
    limits: Limits,
    cancel: CancellationToken,
    on_output: Option<OnOutput>,
) -> Result<CommandResult> {
    let process = Arc::new(process);
    let mut guard = KillOnDrop {
        process: process.clone(),
        armed: true,
    };

    let (chunk_tx, mut chunks) = mpsc::channel(64);
    let reader = Reader::start(output, chunk_tx)?;
    let (exit_tx, mut exit) = oneshot::channel();
    let waited = process.clone();
    thread("sandbox-wait", move || {
        let _ = exit_tx.send(waited.wait());
    })?;

    let mut collector = Collector {
        decoder: Utf8Decoder::default(),
        tail: TailBuffer::new(limits.max_output_bytes),
        on_output,
    };
    let deadline = tokio::time::sleep(limits.timeout);
    tokio::pin!(deadline);

    let mut reading = true;
    let mut exited = false;
    let mut exit_code = None;
    let mut timed_out = false;
    let mut aborted = false;
    // When to stop waiting, once the command has exited or been killed.
    let mut give_up: Option<Instant> = None;
    let mut check_tree = Instant::now();
    let mut killed_leftovers = false;

    while reading || !exited {
        let running = !exited && !timed_out && !aborted;
        // The order matters: a command that never stops printing must not
        // starve cancellation, the timeout or noticing its exit.
        tokio::select! {
            biased;
            () = cancel.cancelled(), if running => {
                aborted = true;
                process.kill();
                give_up = Some(Instant::now() + KILL_GRACE);
            }
            () = &mut deadline, if running => {
                timed_out = true;
                process.kill();
                give_up = Some(Instant::now() + KILL_GRACE);
            }
            () = tokio::time::sleep_until(give_up.unwrap_or_else(Instant::now)), if give_up.is_some() => {
                if exited && reading && limits.kill_leftovers && !killed_leftovers {
                    // Once they are gone, the rest of what they wrote can be taken.
                    process.kill();
                    killed_leftovers = true;
                    give_up = Some(Instant::now() + LAST_READ);
                } else {
                    break;
                }
            }
            status = &mut exit, if !exited => {
                exited = true;
                exit_code = Some(status.context("the waiting thread ended without a status")??);
                let drained = Instant::now() + DRAIN_GRACE;
                give_up = Some(give_up.map_or(drained, |at| at.min(drained)));
            }
            () = tokio::time::sleep_until(check_tree), if exited && reading => {
                if process.tree_exited() {
                    reader.finish();
                }
                check_tree = Instant::now() + TREE_CHECK;
            }
            chunk = chunks.recv(), if reading => match chunk {
                Some(chunk) => collector.push(&chunk),
                None => reading = false,
            },
        }
    }
    // Keep what already arrived.
    for _ in 0..chunks.max_capacity() {
        match chunks.try_recv() {
            Ok(chunk) => collector.push(&chunk),
            Err(_) => break,
        }
    }

    if aborted || timed_out || limits.kill_leftovers {
        process.kill();
    } else {
        process.release();
    }
    guard.armed = false;

    let (output, truncated) = collector.finish();
    Ok(CommandResult {
        // A killed command has no exit status of its own.
        exit_code: exit_code.filter(|_| !aborted && !timed_out),
        output,
        timed_out,
        aborted,
        truncated,
    })
}
