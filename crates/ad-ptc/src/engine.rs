//! One running engine process: JSON lines in and out over its pipes.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ad_core::{CancellationToken, CommandRunner, PermissionMode, ProcessControl, ProcessRequest};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::locate::EngineSetup;

/// The protocol version this host speaks (ptc/engine/PROTOCOL.md).
const VERSION: u64 = 2;
/// How much of the engine's stderr is kept for an error message.
const STDERR_TAIL: usize = 4_000;
/// The key of a message the host makes of a line on the engine's stdout that is not protocol.
/// The engine itself never sends it.
pub(crate) const STRAY: &str = "stray";

pub(crate) struct Engine {
    control: Arc<dyn ProcessControl>,
    /// Lines to write, handled by a thread of its own so that a full pipe never blocks the
    /// runtime.
    writer: std::sync::mpsc::Sender<String>,
    messages: mpsc::UnboundedReceiver<Value>,
    stderr: Arc<Mutex<String>>,
    next_id: u64,
}

fn thread(name: &str, body: impl FnOnce() + Send + 'static) -> Result<()> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(body)
        .map(|_| ())
        .with_context(|| format!("start the {name} thread"))
}

impl Engine {
    /// Starts an engine in `cwd` under `mode` and waits for its `ready` line.
    pub(crate) async fn start(
        runner: &dyn CommandRunner,
        setup: &EngineSetup,
        cwd: &Path,
        mode: PermissionMode,
        ready_within: Duration,
        cancel: &CancellationToken,
    ) -> Result<Engine> {
        let request = ProcessRequest {
            program: setup.node.clone(),
            args: vec![setup.script.to_string_lossy().into_owned()],
            cwd: cwd.to_path_buf(),
            env: vec![("PTC_ENGINE_SHELL_HOST".into(), "1".into())],
            writable_roots: Vec::new(),
        };
        let process = runner.spawn(request, mode).await?;
        let control = process.control;
        let (writer, lines) = std::sync::mpsc::channel::<String>();
        let mut stdin = process.stdin;
        thread("ptc-stdin", move || {
            for line in lines {
                if stdin
                    .write_all(line.as_bytes())
                    .and_then(|()| stdin.flush())
                    .is_err()
                {
                    break;
                }
            }
        })?;
        let stderr = Arc::new(Mutex::new(String::new()));
        let (sender, messages) = mpsc::unbounded_channel();
        {
            let stderr = stderr.clone();
            let stdout = process.stdout;
            thread("ptc-stdout", move || {
                read_messages(stdout, &sender, &stderr)
            })?;
        }
        {
            let stderr = stderr.clone();
            let pipe = process.stderr;
            thread("ptc-stderr", move || read_stderr(pipe, &stderr))?;
        }
        let mut engine = Engine {
            control,
            writer,
            messages,
            stderr,
            next_id: 0,
        };
        let first = tokio::select! {
            message = engine.first_message() => message,
            () = tokio::time::sleep(ready_within) => {
                engine.kill();
                bail!("the engine did not start within {} s", ready_within.as_secs());
            }
            () = cancel.cancelled() => {
                engine.kill();
                bail!("aborted");
            }
        };
        match first {
            Some(message) if message["ready"] == true && message["version"] == VERSION => {
                Ok(engine)
            }
            Some(message) => {
                engine.kill();
                bail!("the engine speaks another protocol: {message}")
            }
            None => {
                let code = engine.exit_code().await;
                bail!(
                    "the engine exited while starting{}{}",
                    exit_text(code),
                    engine.stderr_text()
                )
            }
        }
    }

    /// The first protocol message, past anything else on stdout.
    async fn first_message(&mut self) -> Option<Value> {
        loop {
            let message = self.messages.recv().await?;
            if message.get(STRAY).is_none() {
                return Some(message);
            }
        }
    }

    pub(crate) fn control(&self) -> Arc<dyn ProcessControl> {
        self.control.clone()
    }

    pub(crate) fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    pub(crate) fn send(&self, message: &Value) -> Result<()> {
        self.writer
            .send(format!("{message}\n"))
            .map_err(|_| anyhow::anyhow!("the engine's input is closed"))
    }

    /// The next message; none once the engine's output has ended.
    pub(crate) async fn recv(&mut self) -> Option<Value> {
        self.messages.recv().await
    }

    /// Whether the engine's output has ended; a stray message between cells is dropped.
    pub(crate) fn output_ended(&mut self) -> bool {
        loop {
            match self.messages.try_recv() {
                Ok(message) => {
                    tracing::debug!("PTC engine said something between cells: {message}")
                }
                Err(mpsc::error::TryRecvError::Empty) => return false,
                Err(mpsc::error::TryRecvError::Disconnected) => return true,
            }
        }
    }

    pub(crate) fn kill(&self) {
        self.control.kill();
    }

    /// The exit code once the engine has gone, waiting a little for it.
    pub(crate) async fn exit_code(&self) -> Option<i32> {
        let control = self.control.clone();
        let wait = tokio::task::spawn_blocking(move || control.wait().ok());
        tokio::time::timeout(Duration::from_secs(2), wait)
            .await
            .ok()?
            .ok()?
    }

    /// The last of what the engine wrote to stderr, for an error message.
    pub(crate) fn stderr_text(&self) -> String {
        let text = self.stderr.lock().unwrap_or_else(PoisonError::into_inner);
        let text = text.trim();
        if text.is_empty() {
            String::new()
        } else {
            format!(":\n{text}")
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.kill();
    }
}

pub(crate) fn exit_text(code: Option<i32>) -> String {
    code.map(|code| format!(" (exit code {code})"))
        .unwrap_or_default()
}

fn keep_tail(text: &mut String) {
    if text.len() > 2 * STDERR_TAIL {
        let mut start = text.len() - STDERR_TAIL;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        text.drain(..start);
    }
}

fn read_messages(
    stdout: Box<dyn Read + Send>,
    sender: &mpsc::UnboundedSender<Value>,
    stderr: &Mutex<String>,
) {
    // Split on bytes: a line that is not UTF-8 (a child writing in the console's code page) must
    // not end the reading, which `lines()` would do.
    for line in BufReader::new(stdout).split(b'\n') {
        let Ok(line) = line else { break };
        let line = String::from_utf8_lossy(&line);
        let line = line.trim_end_matches('\r');
        // The engine starts each protocol line with a newline of its own (worker.mjs).
        if line.is_empty() {
            continue;
        }
        let message = match serde_json::from_str::<Value>(line) {
            Ok(message) if message.is_object() => message,
            // Written to fd 1 past the engine's capture (fs.writeSync(1, ...), a child started
            // with stdio 'inherit'): the running cell shows it; it also helps explain a crash.
            _ => {
                let mut text = stderr.lock().unwrap_or_else(PoisonError::into_inner);
                text.push_str(line);
                text.push('\n');
                keep_tail(&mut text);
                serde_json::json!({ STRAY: line })
            }
        };
        if sender.send(message).is_err() {
            break;
        }
    }
}

fn read_stderr(pipe: Box<dyn Read + Send>, stderr: &Mutex<String>) {
    let mut reader = BufReader::new(pipe);
    let mut buffer = [0u8; 4096];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let mut text = stderr.lock().unwrap_or_else(PoisonError::into_inner);
                text.push_str(&String::from_utf8_lossy(&buffer[..read]));
                keep_tail(&mut text);
            }
        }
    }
}
