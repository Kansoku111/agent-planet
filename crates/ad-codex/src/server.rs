//! One Codex app-server process, spoken to in its JSON-RPC over stdio: one JSON object per
//! line, without the `jsonrpc` field.
//!
//! The process starts on first use, stops after [`Options::idle`] without use, and starts again
//! on the next one. The [`Handler`] hears everything in the order the process sent it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::home::{self, Runtime};
use crate::install::Program;

/// The old app's values.
pub const IDLE_AFTER: Duration = Duration::from_secs(5 * 60);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a process gets to leave after its stdin closed.
const EXIT_GRACE: Duration = Duration::from_millis(1500);
const CLOSED: &str = "アプリを終了しています";

/// The program to start, looked up at each start so that a changed setting applies.
pub type ProgramSource = Arc<dyn Fn() -> anyhow::Result<Program> + Send + Sync>;

pub struct Options {
    pub runtime: Runtime,
    /// `CODEX_HOME`.
    pub home: PathBuf,
    /// The work server's folder. The account server runs in an empty one inside `home`.
    pub work_cwd: PathBuf,
    pub program: ProgramSource,
    pub idle: Duration,
    pub request_timeout: Duration,
}

/// What a server reports. Called from the task that reads the process, one line at a time, so
/// the order is the process's order. Must not block.
pub trait Handler: Send + Sync + 'static {
    fn notification(&self, _method: &str, _params: &Value) {}

    /// A request to the client; answer with [`AppServer::respond`] or [`AppServer::reject`].
    fn request(&self, server: &AppServer, id: Value, _method: &str, _params: Value) {
        // The account server allows nothing, whatever it asks.
        let _ = server.reject(
            &id,
            -32601,
            "Agent Planet image runtime does not allow this operation",
        );
    }

    /// The process is gone and every request in flight failed. `idle`: stopped for lack of use,
    /// as expected.
    fn stopped(&self, _error: &str, _idle: bool) {}
}

/// Answers nothing: every request to the client is refused.
pub struct Silent;

impl Handler for Silent {}

/// What [`AppServer::subscribe`] sends.
#[derive(Clone, Debug)]
pub enum ServerEvent {
    Notification { method: String, params: Arc<Value> },
    Stopped,
}

struct Pending {
    method: String,
    reply: oneshot::Sender<Result<Value, String>>,
}

struct Connection {
    id: u64,
    /// Dropping the last sender closes the process's stdin.
    writer: mpsc::UnboundedSender<String>,
    kill: CancellationToken,
    exited: CancellationToken,
    /// `initialize` was answered.
    ready: bool,
}

#[derive(Default)]
struct State {
    /// Bumped by every stop, so that a start in progress notices.
    generation: u64,
    connection: Option<Connection>,
    pending: HashMap<u64, Pending>,
    next_request: u64,
    next_connection: u64,
    /// Leases held.
    busy: usize,
    /// A sign-in waits for the browser: idle stops wait too.
    keep_alive: bool,
    /// Names the one idle timer that counts.
    idle_epoch: u64,
    /// Cancelled once the stop in progress is over.
    stopping: Option<CancellationToken>,
    /// The app is stopping: no further start.
    closed: bool,
}

pub struct AppServer {
    options: Options,
    handler: Arc<dyn Handler>,
    state: Mutex<State>,
    /// One start at a time; the others wait for it.
    starting: tokio::sync::Mutex<()>,
    subscribers: Mutex<Vec<mpsc::UnboundedSender<ServerEvent>>>,
    /// `work-state/`, or this instance's `runtime-state/<uuid>/`.
    state_dir: PathBuf,
    this: Weak<AppServer>,
}

/// Keeps the server up while held.
pub struct Lease {
    server: Arc<AppServer>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.server.state().busy -= 1;
        self.server.schedule_idle();
    }
}

impl Drop for AppServer {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some(connection) = state.connection.take() {
            connection.kill.cancel();
        }
    }
}

impl AppServer {
    pub fn new(options: Options, handler: Arc<dyn Handler>) -> Arc<Self> {
        let state_dir = match options.runtime {
            Runtime::Work => options.home.join("work-state"),
            Runtime::Account => options
                .home
                .join("runtime-state")
                .join(uuid::Uuid::new_v4().to_string()),
        };
        Arc::new_cyclic(|this| AppServer {
            options,
            handler,
            state: Mutex::default(),
            starting: tokio::sync::Mutex::new(()),
            subscribers: Mutex::default(),
            state_dir,
            this: this.clone(),
        })
    }

    pub fn home(&self) -> &Path {
        &self.options.home
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a process is up (or coming up).
    pub fn running(&self) -> bool {
        self.state().connection.is_some()
    }

    /// Starts the server if needed and keeps it up while the lease is held.
    pub async fn lease(self: &Arc<Self>) -> anyhow::Result<Lease> {
        {
            let mut state = self.state();
            state.busy += 1;
            state.idle_epoch += 1;
        }
        // Released on drop, also when the start fails or the caller gives up.
        let lease = Lease {
            server: self.clone(),
        };
        self.start().await?;
        Ok(lease)
    }

    /// While true, the idle stop waits.
    pub fn set_keep_alive(&self, keep: bool) {
        self.state().keep_alive = keep;
        self.schedule_idle();
    }

    fn schedule_idle(&self) {
        let epoch = {
            let mut state = self.state();
            state.idle_epoch += 1;
            if state.busy > 0 || state.keep_alive || state.connection.is_none() {
                return;
            }
            state.idle_epoch
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let server = self.this.clone();
        let idle = self.options.idle;
        runtime.spawn(async move {
            tokio::time::sleep(idle).await;
            if let Some(server) = server.upgrade() {
                server.stop_if(Some(epoch)).await;
            }
        });
    }

    /// Receives every notification from now on.
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<ServerEvent> {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sender);
        receiver
    }

    fn publish(&self, event: ServerEvent) {
        self.subscribers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|subscriber| subscriber.send(event.clone()).is_ok());
    }

    async fn start(&self) -> anyhow::Result<()> {
        let _one = self.starting.lock().await;
        loop {
            let stopping = {
                let state = self.state();
                if state.closed {
                    bail!(CLOSED);
                }
                if state.connection.as_ref().is_some_and(|c| c.ready) {
                    return Ok(());
                }
                state.stopping.clone()
            };
            match stopping {
                Some(stopping) => stopping.cancelled().await,
                None => break,
            }
        }
        let generation = self.state().generation;
        match self.start_process(generation).await {
            Ok(()) => Ok(()),
            Err(error) => {
                if self.state().generation == generation {
                    self.stop().await;
                }
                Err(error)
            }
        }
    }

    async fn start_process(&self, generation: u64) -> anyhow::Result<()> {
        let stopped = || anyhow!("Codex app-server stopped during startup");
        let runtime = self.options.runtime;
        let (home, state_dir) = (self.options.home.clone(), self.state_dir.clone());
        tokio::task::spawn_blocking(move || {
            home::prepare(runtime, &home)?;
            std::fs::create_dir_all(&state_dir)
                .with_context(|| format!("cannot create {}", state_dir.display()))
        })
        .await??;
        if self.state().generation != generation {
            return Err(stopped());
        }
        let program = (self.options.program)()?;
        let cwd = match runtime {
            Runtime::Work => self.options.work_cwd.clone(),
            Runtime::Account => home::empty_cwd(&self.options.home),
        };
        let mut command = Command::new(&program.path);
        command
            .args(&program.args)
            .args(home::app_server_args(
                runtime,
                &self.options.home,
                &self.state_dir,
            ))
            .current_dir(&cwd)
            .env_clear()
            .envs(home::codex_environment(
                &self.options.home,
                std::env::vars_os(),
            ))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut command = CommandWrap::from(command);
        // On Windows the job also ends the tree if Agent Planet itself dies.
        command.wrap(KillOnDrop);
        #[cfg(windows)]
        {
            use windows::Win32::System::Threading::CREATE_NO_WINDOW;
            command.wrap(process_wrap::tokio::CreationFlags(CREATE_NO_WINDOW));
            command.wrap(process_wrap::tokio::JobObject);
        }
        #[cfg(unix)]
        command.wrap(process_wrap::tokio::ProcessGroup::leader());

        let mut child = command
            .spawn()
            .map_err(|error| anyhow!("Bundled Codex could not start: {:?}", error.kind()))?;
        let stdin = child.stdin().take().context("stdin is not piped")?;
        let stdout = child.stdout().take().context("stdout is not piped")?;
        // stderr may include service diagnostics; it is read (a full pipe would block the
        // process) and thrown away, so that no token or configuration reaches a log or a window.
        if let Some(mut stderr) = child.stderr().take() {
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                while let Ok(1..) = stderr.read(&mut buffer).await {}
            });
        }
        let kill = CancellationToken::new();
        let exited = CancellationToken::new();
        let (writer, lines) = mpsc::unbounded_channel();
        let id = {
            let mut state = self.state();
            if state.generation != generation || state.closed {
                // Dropping the child kills it.
                return Err(stopped());
            }
            state.next_connection += 1;
            let id = state.next_connection;
            state.connection = Some(Connection {
                id,
                writer,
                kill: kill.clone(),
                exited: exited.clone(),
                ready: false,
            });
            id
        };
        tokio::spawn(own(child, kill, exited, self.this.clone(), id));
        tokio::spawn(write_lines(stdin, lines, self.this.clone(), id));
        tokio::spawn(read_lines(stdout, self.this.clone(), id));

        self.request(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "agent_desk",
                    "title": "Agent Planet",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )
        .await?;
        self.notify("initialized", json!({}));
        {
            let mut state = self.state();
            match state.connection.as_mut() {
                Some(connection) if connection.id == id => connection.ready = true,
                _ => return Err(stopped()),
            }
        }
        self.schedule_idle();
        Ok(())
    }

    fn write(&self, message: &Value) -> anyhow::Result<()> {
        match &self.state().connection {
            Some(connection) => connection
                .writer
                .send(format!("{message}\n"))
                .map_err(|_| anyhow!("Codex transport closed")),
            None => bail!("Codex transport closed"),
        }
    }

    /// A request to the running server (start it with [`Self::lease`] first).
    pub async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let (reply, answer) = oneshot::channel();
        let id = {
            let mut state = self.state();
            state.next_request += 1;
            let id = state.next_request;
            let Some(connection) = &state.connection else {
                bail!("Codex transport closed");
            };
            let mut message = json!({ "id": id, "method": method });
            // `account/logout` and `account/rateLimits/read` take no parameters.
            if !params.is_null() {
                message["params"] = params;
            }
            connection
                .writer
                .send(format!("{message}\n"))
                .map_err(|_| anyhow!("Codex transport closed"))?;
            state.pending.insert(
                id,
                Pending {
                    method: method.to_string(),
                    reply,
                },
            );
            id
        };
        match tokio::time::timeout(self.options.request_timeout, answer).await {
            Ok(Ok(result)) => result.map_err(|error| anyhow!(error)),
            Ok(Err(_)) => bail!("Codex transport closed"),
            Err(_) => {
                self.state().pending.remove(&id);
                bail!("Codex {method} timed out")
            }
        }
    }

    pub fn notify(&self, method: &str, params: Value) {
        let _ = self.write(&json!({ "method": method, "params": params }));
    }

    pub fn respond(&self, id: &Value, result: Value) -> anyhow::Result<()> {
        self.write(&json!({ "id": id, "result": result }))
    }

    pub fn reject(&self, id: &Value, code: i64, message: &str) -> anyhow::Result<()> {
        self.write(&json!({ "id": id, "error": { "code": code, "message": message } }))
    }

    /// One line from connection `connection`.
    fn received(&self, connection: u64, line: &str) {
        let Ok(mut message) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let current = |state: &State| {
            state
                .connection
                .as_ref()
                .is_some_and(|c| c.id == connection)
        };
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_string);
        let params = match message.get_mut("params").map(Value::take) {
            Some(Value::Null) | None => json!({}),
            Some(params) => params,
        };
        match (message.get("id").cloned(), method) {
            (Some(id), Some(method)) => {
                if current(&self.state()) {
                    self.handler.request(self, id, &method, params);
                }
            }
            (Some(id), None) => {
                let pending = {
                    let mut state = self.state();
                    if !current(&state) {
                        return;
                    }
                    id.as_u64().and_then(|id| state.pending.remove(&id))
                };
                let Some(pending) = pending else { return };
                let result = match message.get("error").filter(|error| !error.is_null()) {
                    Some(error) => Err(format!(
                        "Codex {}: {}",
                        pending.method,
                        match error["message"].as_str() {
                            Some(text) => text.to_string(),
                            None => error["code"].to_string(),
                        }
                    )),
                    None => Ok(message
                        .get_mut("result")
                        .map(Value::take)
                        .unwrap_or(Value::Null)),
                };
                let _ = pending.reply.send(result);
            }
            (None, Some(method)) => {
                if current(&self.state()) {
                    self.handler.notification(&method, &params);
                    self.publish(ServerEvent::Notification {
                        method,
                        params: Arc::new(params),
                    });
                }
            }
            (None, None) => {}
        }
    }

    /// Fails everything waiting on the connection that is gone.
    fn failed(&self, pending: HashMap<u64, Pending>, error: &str, idle: bool) {
        for (_, request) in pending {
            let _ = request.reply.send(Err(error.to_string()));
        }
        self.handler.stopped(error, idle);
        self.publish(ServerEvent::Stopped);
    }

    /// The process of connection `connection` ended or its pipes broke.
    fn lost(&self, connection: u64, error: &str) {
        let (gone, pending) = {
            let mut state = self.state();
            if state.connection.as_ref().is_none_or(|c| c.id != connection) {
                return;
            }
            (state.connection.take(), std::mem::take(&mut state.pending))
        };
        if let Some(gone) = gone {
            gone.kill.cancel();
        }
        self.failed(pending, error, false);
    }

    /// Stops the process and waits for it.
    pub async fn stop(&self) {
        self.stop_if(None).await;
    }

    /// Stops for good, as the app does. A delayed read still pending then (the usage limits
    /// after a turn) must not start the process again.
    pub async fn close(&self) {
        self.state().closed = true;
        self.stop().await;
    }

    /// `idle_epoch`: only if the server is still unused since that idle timer started.
    async fn stop_if(&self, idle_epoch: Option<u64>) {
        let (connection, pending, done, earlier) = {
            let mut state = self.state();
            if let Some(epoch) = idle_epoch
                && (state.idle_epoch != epoch || state.busy > 0 || state.keep_alive)
            {
                return;
            }
            state.generation += 1;
            state.idle_epoch += 1;
            match state.stopping.clone() {
                Some(earlier) => (
                    None,
                    HashMap::new(),
                    CancellationToken::new(),
                    Some(earlier),
                ),
                None => {
                    let done = CancellationToken::new();
                    state.stopping = Some(done.clone());
                    (
                        state.connection.take(),
                        std::mem::take(&mut state.pending),
                        done,
                        None,
                    )
                }
            }
        };
        if let Some(earlier) = earlier {
            earlier.cancelled().await;
            return;
        }
        if let Some(connection) = connection {
            self.failed(pending, "Codex app-server stopped", idle_epoch.is_some());
            let Connection {
                writer,
                kill,
                exited,
                ..
            } = connection;
            // Closing stdin asks it to leave.
            drop(writer);
            if tokio::time::timeout(EXIT_GRACE, exited.cancelled())
                .await
                .is_err()
            {
                kill.cancel();
                let _ = tokio::time::timeout(Duration::from_secs(5), exited.cancelled()).await;
            }
            kill.cancel();
        }
        self.cleanup_runtime();
        self.state().stopping = None;
        done.cancel();
    }

    /// The account server's diagnostics and databases are thrown away; sign-in files and the
    /// work server's state stay.
    fn cleanup_runtime(&self) {
        if self.options.runtime != Runtime::Account {
            return;
        }
        let parent = self.options.home.join("runtime-state");
        if let Err(error) = home::remove_owned_folder(&parent, &self.state_dir) {
            // A handle still open on Windows; the folder is left behind.
            tracing::warn!("Codex runtime cleanup deferred: {error}");
        }
    }
}

async fn read_lines(stdout: ChildStdout, server: Weak<AppServer>, connection: u64) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Some(server) = server.upgrade() else {
            return;
        };
        server.received(connection, &line);
    }
    if let Some(server) = server.upgrade() {
        server.lost(connection, "Codex app-server stopped");
    }
}

async fn write_lines(
    mut stdin: ChildStdin,
    mut lines: mpsc::UnboundedReceiver<String>,
    server: Weak<AppServer>,
    connection: u64,
) {
    while let Some(line) = lines.recv().await {
        let written = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        };
        if written.await.is_err() {
            if let Some(server) = server.upgrade() {
                server.lost(connection, "Codex transport closed");
            }
            return;
        }
    }
    // Every sender is gone: dropping stdin closes the pipe.
}

async fn own(
    mut child: Box<dyn ChildWrapper>,
    kill: CancellationToken,
    exited: CancellationToken,
    server: Weak<AppServer>,
    connection: u64,
) {
    // `inner_mut` waits for the direct child only; the wrapper would wait for every process
    // in the job.
    let on_its_own = tokio::select! {
        _ = child.inner_mut().wait() => true,
        _ = kill.cancelled() => false,
    };
    // Also ends the grandchildren, which closes the pipes they hold.
    if let Err(error) = child.start_kill() {
        tracing::debug!("killing the Codex app-server: {error}");
    }
    let _ = child.wait().await;
    exited.cancel();
    if on_its_own {
        // The reader delivers what is still in the pipe before this gives up on it.
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Some(server) = server.upgrade() {
            server.lost(connection, "Codex app-server stopped");
        }
    }
}
