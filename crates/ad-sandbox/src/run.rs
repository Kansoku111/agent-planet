//! Following one started command: output, timeout, cancellation and exit.

use std::io::{PipeReader, Read};
use std::sync::Arc;
use std::time::Duration;

use ad_core::{CancellationToken, CommandResult};
use anyhow::{Context, Result};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::output::{TailBuffer, Utf8Decoder};
use crate::platform::Process;

/// How long output is still read after the shell exits. A background process
/// that inherited the pipe would otherwise keep the call open.
const DRAIN_GRACE: Duration = Duration::from_secs(1);
/// How long to wait for a killed process tree to disappear.
const KILL_GRACE: Duration = Duration::from_secs(5);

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
fn thread(name: &str, body: impl FnOnce() + Send + 'static) -> Result<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(body)
        .map(drop)
        .with_context(|| format!("start the {name} thread"))
}

fn read_into(mut pipe: PipeReader, chunks: mpsc::Sender<Vec<u8>>) {
    let mut buffer = [0u8; 8192];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if chunks.blocking_send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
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
    let mut guard = KillOnDrop { process: process.clone(), armed: true };

    let (chunk_tx, mut chunks) = mpsc::channel(64);
    thread("sandbox-output", move || read_into(output, chunk_tx))?;
    let (exit_tx, mut exit) = oneshot::channel();
    let waited = process.clone();
    thread("sandbox-wait", move || {
        let _ = exit_tx.send(waited.wait());
    })?;

    let mut collector =
        Collector { decoder: Utf8Decoder::default(), tail: TailBuffer::new(limits.max_output_bytes), on_output };
    let deadline = tokio::time::sleep(limits.timeout);
    tokio::pin!(deadline);

    let mut reading = true;
    let mut exited = false;
    let mut exit_code = None;
    let mut timed_out = false;
    let mut aborted = false;
    // When to stop waiting, once the command has exited or been killed.
    let mut give_up: Option<Instant> = None;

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
                break;
            }
            status = &mut exit, if !exited => {
                exited = true;
                exit_code = Some(status.context("the waiting thread ended without a status")??);
                let drained = Instant::now() + DRAIN_GRACE;
                give_up = Some(give_up.map_or(drained, |at| at.min(drained)));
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
