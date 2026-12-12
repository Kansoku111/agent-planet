//! The engines of the tasks, and running one cell: the relay of its commands, its time limit,
//! stopping it, and telling the model when its variables were lost.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ad_core::{
    CancellationToken, CommandRequest, CommandResult, PermissionMode, ProcessControl, ToolContext,
    ToolOutput,
};
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use serde_json::{Value, json};

use crate::engine::{Engine, STRAY, exit_text};
use crate::locate::{EngineSetup, Locator};
use crate::tool::{Host, ShCall};

/// Put before the first request of a turn whose engine was lost since the model's last
/// `js` call (the server restarted, the turn was stopped, the permission mode changed).
pub const TURN_NOTE: &str = "[Agent Desk: the JavaScript REPL behind the js tool was restarted since your last js call, so every name declared in earlier calls is gone. Recreate what you still need.]";
const CELL_NOTE: &str = "[the JavaScript REPL was restarted before this call, so every name declared in earlier calls is gone]";
/// The command default of the engine (`sh` without a timeout), used if a request lacks one.
const SH_TIMEOUT_SECS: f64 = 300.0;
/// How often a cell whose time limit is paused for an approval looks again.
const PAUSE_CHECK: Duration = Duration::from_secs(1);
/// How long the cancelled commands of a returned cell get to end (the runner's kill grace).
const SETTLE_WITHIN: Duration = Duration::from_secs(5);
/// How much of what was written straight to the engine's stdout a cell shows (its own limit).
const STRAY_LIMIT: usize = 30_000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Debug)]
pub struct Limits {
    /// A cell's time limit unless the call gives one (ptc-zero's 600 s).
    pub cell_timeout: Duration,
    /// The most a call may ask for.
    pub max_cell_timeout: Duration,
    /// How long a starting engine may take to say it is ready. Generous: a cold start of Node
    /// under a saturated CPU took about a minute on the user's PC.
    pub ready_within: Duration,
    /// Engines kept at once. Each is a Node process of some 40 MB; beyond this the one unused
    /// the longest is ended (its task is told on its next turn).
    pub max_engines: usize,
    /// An engine used this recently is never ended for the limit: its task is probably between
    /// two calls of one turn. With 9 to 18 tasks working at once and no such rule, the limit
    /// ended engines mid-turn in 28% of a model's calls (755 of 2,714), and calls that used a
    /// name from an earlier call failed (docs/ptc.md, 2026-12-12).
    pub keep_recent: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            cell_timeout: Duration::from_secs(600),
            max_cell_timeout: Duration::from_secs(3600),
            ready_within: Duration::from_secs(120),
            max_engines: 8,
            keep_recent: Duration::from_secs(600),
        }
    }
}

/// The engines of all tasks, by task.
pub struct Engines {
    locator: Locator,
    limits: Limits,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

impl Engines {
    pub fn new(locator: Locator, limits: Limits) -> Self {
        Self {
            locator,
            limits,
            sessions: Mutex::default(),
        }
    }

    /// What starts an engine, or why PTC cannot be used.
    pub fn setup(&self) -> Result<EngineSetup, String> {
        self.locator.setup()
    }

    pub(crate) fn session(&self, key: &str) -> Arc<Session> {
        lock(&self.sessions)
            .entry(key.to_string())
            .or_insert_with(|| Arc::new(Session::default()))
            .clone()
    }

    /// Whether the task has an engine running.
    pub fn running(&self, key: &str) -> bool {
        let session = lock(&self.sessions).get(key).cloned();
        session.is_some_and(|session| lock(&session.flags).control.is_some())
    }

    /// Ends the task's engine (a stopped turn, a task switched back to native). Its model is
    /// told on its next PTC turn if it had used the engine.
    pub fn close(&self, key: &str) {
        let session = lock(&self.sessions).get(key).cloned();
        if let Some(session) = session {
            session.end(true);
        }
    }

    /// Ends the task's engine and forgets the task (it was deleted).
    pub fn forget(&self, key: &str) {
        let session = lock(&self.sessions).remove(key);
        if let Some(session) = session {
            session.end(false);
        }
    }

    /// Ends every engine (the server stops).
    pub fn close_all(&self) {
        let sessions: Vec<_> = lock(&self.sessions)
            .drain()
            .map(|(_, session)| session)
            .collect();
        for session in sessions {
            session.end(false);
        }
    }

    /// Called as a PTC turn starts: the note for the model if the variables it may count on are
    /// gone. `history_has_js`: the conversation has `js` calls, which matters after a restart of
    /// the server, when nothing else is known. An engine started for another folder or mode
    /// ends here.
    pub fn turn_note(
        &self,
        key: &str,
        mode: PermissionMode,
        cwd: &Path,
        history_has_js: bool,
    ) -> Option<&'static str> {
        let session = self.session(key);
        let mut flags = lock(&session.flags);
        let moved = flags.mode.is_some_and(|old| old != mode)
            || flags.cwd.as_deref().is_some_and(|old| old != cwd);
        if moved && flags.control.is_some() {
            flags.stop(true);
        }
        let owes = flags
            .owes_note
            .unwrap_or(history_has_js && flags.control.is_none());
        flags.owes_note = Some(false);
        owes.then_some(TURN_NOTE)
    }

    /// Ends the engines unused the longest beyond the limit, except `keep`'s, busy ones and
    /// those used within `keep_recent`.
    fn trim(&self, keep: &str) {
        let sessions: Vec<(String, Arc<Session>)> = lock(&self.sessions)
            .iter()
            .map(|(key, session)| (key.clone(), session.clone()))
            .collect();
        let mut idle: Vec<(Option<Instant>, Arc<Session>)> = Vec::new();
        let mut running: usize = 0;
        for (key, session) in sessions {
            let flags = lock(&session.flags);
            if flags.control.is_none() {
                continue;
            }
            running += 1;
            let recent = flags
                .last_used
                .is_some_and(|used| used.elapsed() < self.limits.keep_recent);
            if key != keep && !flags.busy && !recent {
                idle.push((flags.last_used, session.clone()));
            }
        }
        idle.sort_by_key(|(used, _)| *used);
        for (_, session) in idle
            .into_iter()
            .take(running.saturating_sub(self.limits.max_engines))
        {
            session.end(true);
        }
    }
}

/// One task's engine.
#[derive(Default)]
pub(crate) struct Session {
    /// Held by the running cell: cells run one at a time.
    engine: tokio::sync::Mutex<Option<Engine>>,
    flags: Mutex<Flags>,
}

#[derive(Default)]
struct Flags {
    /// The running engine's, also for ending it while a cell holds `engine`.
    control: Option<Arc<dyn ProcessControl>>,
    /// Bumped whenever the engine is ended from outside its cell.
    generation: u64,
    mode: Option<PermissionMode>,
    cwd: Option<PathBuf>,
    /// Cells the running engine has run.
    cells: u64,
    /// Whether the model must hear that its variables are gone; none: not known yet.
    owes_note: Option<bool>,
    busy: bool,
    last_used: Option<Instant>,
}

impl Flags {
    fn stop(&mut self, tell: bool) {
        if let Some(control) = self.control.take() {
            control.kill();
            if tell && self.cells > 0 {
                self.owes_note = Some(true);
            }
        }
        self.generation += 1;
        self.cells = 0;
    }
}

/// Time spent waiting for the user's approval does not count against the cell's limit.
#[derive(Default)]
struct Pauses {
    open: usize,
    since: Option<Instant>,
    total: Duration,
}

impl Pauses {
    fn begin(&mut self) {
        if self.open == 0 {
            self.since = Some(Instant::now());
        }
        self.open += 1;
    }

    fn end(&mut self) {
        self.open = self.open.saturating_sub(1);
        if self.open == 0
            && let Some(since) = self.since.take()
        {
            self.total += since.elapsed();
        }
    }
}

impl Session {
    fn end(&self, tell: bool) {
        lock(&self.flags).stop(tell);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run(
        &self,
        engines: &Engines,
        setup: &EngineSetup,
        code: &str,
        data: Option<Value>,
        timeout_secs: Option<f64>,
        call_id: &str,
        ctx: &ToolContext,
        host: Arc<dyn Host>,
        cancel: CancellationToken,
    ) -> ToolOutput {
        let limits = &engines.limits;
        let mut slot = tokio::select! {
            slot = self.engine.lock() => slot,
            () = cancel.cancelled() => return ToolOutput::error("[aborted]"),
        };
        let mut note = false;
        {
            let mut flags = lock(&self.flags);
            let ended = flags.control.is_none();
            let moved =
                flags.mode != Some(ctx.mode) || flags.cwd.as_deref() != Some(ctx.cwd.as_path());
            let crashed = slot.as_mut().is_some_and(|engine| engine.has_ended());
            if slot.is_some() && (ended || moved || crashed) {
                if !ended && flags.cells > 0 {
                    note = true;
                }
                flags.stop(false);
                *slot = None;
            }
            if flags.owes_note == Some(true) {
                note = true;
            }
            flags.owes_note = Some(false);
        }
        if slot.is_none() {
            match Engine::start(
                ctx.runner.as_ref(),
                setup,
                &ctx.cwd,
                ctx.mode,
                limits.ready_within,
                &cancel,
            )
            .await
            {
                Ok(engine) => {
                    let mut flags = lock(&self.flags);
                    flags.control = Some(engine.control());
                    flags.mode = Some(ctx.mode);
                    flags.cwd = Some(ctx.cwd.clone());
                    flags.cells = 0;
                    *slot = Some(engine);
                }
                Err(_) if cancel.is_cancelled() => return ToolOutput::error("[aborted]"),
                Err(error) => {
                    return ToolOutput::error(format!(
                        "Error: the JavaScript engine could not start: {error:#}"
                    ));
                }
            }
            engines.trim_later(self);
        }
        let generation = {
            let mut flags = lock(&self.flags);
            flags.cells += 1;
            flags.busy = true;
            flags.last_used = Some(Instant::now());
            flags.generation
        };
        let output = self
            .cell(
                &mut slot,
                limits,
                code,
                data,
                timeout_secs,
                call_id,
                ctx,
                host,
                &cancel,
            )
            .await;
        let mut flags = lock(&self.flags);
        flags.busy = false;
        flags.last_used = Some(Instant::now());
        // Ended from outside while the cell ran (the task was deleted or trimmed).
        if flags.generation != generation {
            *slot = None;
        }
        drop(flags);
        let mut output = output;
        if note && let Some(ad_core::ContentBlock::Text { text }) = output.content.first_mut() {
            *text = format!("{CELL_NOTE}\n{text}");
        }
        output
    }

    #[allow(clippy::too_many_arguments)]
    async fn cell(
        &self,
        slot: &mut Option<Engine>,
        limits: &Limits,
        code: &str,
        data: Option<Value>,
        timeout_secs: Option<f64>,
        call_id: &str,
        ctx: &ToolContext,
        host: Arc<dyn Host>,
        cancel: &CancellationToken,
    ) -> ToolOutput {
        let Some(engine) = slot.as_mut() else {
            return ToolOutput::error("Error: the JavaScript engine is not running");
        };
        // Capped before the conversion: from_secs_f64 panics on a value like 1e30, which left the
        // session marked busy.
        let timeout = timeout_secs
            .map(|seconds| {
                Duration::from_secs_f64(seconds.min(limits.max_cell_timeout.as_secs_f64()))
            })
            .unwrap_or(limits.cell_timeout)
            .min(limits.max_cell_timeout);
        let id = engine.next_id();
        let mut message = json!({ "id": id, "code": code });
        if let Some(data) = data {
            message["data"] = data;
        }
        if let Err(error) = engine.send(&message) {
            lock(&self.flags).stop(false);
            *slot = None;
            return ToolOutput::error(format!(
                "Error: {error:#}; the REPL starts again on the next call"
            ));
        }
        let pauses = Arc::new(Mutex::new(Pauses::default()));
        let mut shells: FuturesUnordered<BoxFuture<'static, (Value, String)>> =
            FuturesUnordered::new();
        // The engine's numbers of the commands still running.
        let mut pending: Vec<Value> = Vec::new();
        // What reached the engine's stdout past its capture while the cell ran.
        let mut stray = String::new();
        let commands = cancel.child_token();
        // The commands of a cell that ends any other way stop with it.
        let _commands = commands.clone().drop_guard();
        let started = Instant::now();
        loop {
            let (open, paused) = {
                let pauses = lock(&pauses);
                (pauses.open > 0, pauses.total)
            };
            let wait = if open {
                PAUSE_CHECK
            } else {
                (timeout + paused).saturating_sub(started.elapsed())
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    lock(&self.flags).stop(true);
                    *slot = None;
                    return ToolOutput::error("[aborted: the call was stopped and the REPL ended with it]");
                }
                () = tokio::time::sleep(wait) => {
                    if open || started.elapsed() < timeout + lock(&pauses).total {
                        continue;
                    }
                    lock(&self.flags).stop(false);
                    *slot = None;
                    return ToolOutput::error(format!(
                        "Error: timed out after {} s; the REPL was restarted and its variables were lost",
                        timeout.as_secs()
                    ));
                }
                Some((call, output)) = shells.next(), if !shells.is_empty() => {
                    pending.retain(|number| *number != call);
                    let Some(engine) = slot.as_ref() else { break };
                    // A closed input shows up as the engine's end below.
                    let _ = engine.send(&json!({ "callId": call, "output": output }));
                }
                message = engine_recv(slot) => match message {
                    None => {
                        let (code, stderr) = match slot.as_ref() {
                            Some(engine) => (engine.exit_code().await, engine.stderr_text()),
                            None => (None, String::new()),
                        };
                        let ended_from_outside = lock(&self.flags).control.is_none();
                        lock(&self.flags).stop(false);
                        *slot = None;
                        if ended_from_outside {
                            return ToolOutput::error("[the REPL was ended by Agent Planet]");
                        }
                        return ToolOutput::error(format!(
                            "Error: REPL process exited{}; variables were lost{stderr}",
                            exit_text(code)
                        ));
                    }
                    Some(message) if message["call"] == "sh" => {
                        pending.push(message["callId"].clone());
                        shells.push(shell(message, call_id, ctx, host.clone(), pauses.clone(), commands.clone()));
                    }
                    Some(message) if message.get(STRAY).is_some() => {
                        if stray.len() < STRAY_LIMIT {
                            stray.push_str(message[STRAY].as_str().unwrap_or_default());
                            stray.push('\n');
                        }
                    }
                    Some(message) if message["id"] == id => {
                        let mut text = message["output"].as_str().unwrap_or_default().to_string();
                        if !stray.is_empty() {
                            if stray.len() >= STRAY_LIMIT {
                                stray.push_str("[... more cut]\n");
                            }
                            text = format!("[written straight to stdout:]\n{stray}{text}");
                        }
                        if !shells.is_empty() {
                            let stopped = shells.len();
                            commands.cancel();
                            if let Some(engine) = slot.as_ref() {
                                settle(engine, &mut shells, &mut pending).await;
                            }
                            text.push_str(&format!(
                                "\n[{stopped} sh command(s) were still running when this call returned, and were stopped; await every sh in the call that starts it]"
                            ));
                        }
                        let mut output = ToolOutput::text(text);
                        output.is_error = message["ok"] != true;
                        // For the UI, never shown to the model (PROTOCOL.md): the files the cell
                        // changed through write/edit/editLines, for the edit marks, and how often it
                        // called each helper.
                        let mut details = serde_json::Map::new();
                        if let Some(changes) = message.get("changes").filter(|list| list.is_array()) {
                            details.insert("changes".into(), changes.clone());
                        }
                        if let Some(ops) = message.get("ops").filter(|ops| ops.is_object()) {
                            details.insert("ops".into(), ops.clone());
                        }
                        if !details.is_empty() {
                            output.details = Some(Value::Object(details));
                        }
                        return output;
                    }
                    Some(other) => tracing::debug!("PTC engine said something unexpected: {other}"),
                },
            }
        }
        ToolOutput::error("Error: the JavaScript engine is not running")
    }
}

/// The commands of a cell that returned without awaiting them: they were cancelled, so each
/// finishes as aborted (its item closes too), and the engine hears so, or its promise would
/// never settle and a later `await` on it would hang the call to its time limit.
async fn settle(
    engine: &Engine,
    shells: &mut FuturesUnordered<BoxFuture<'static, (Value, String)>>,
    pending: &mut Vec<Value>,
) {
    let _ = tokio::time::timeout(SETTLE_WITHIN, async {
        while let Some((call, output)) = shells.next().await {
            pending.retain(|number| *number != call);
            let _ = engine.send(&json!({ "callId": call, "output": output }));
        }
    })
    .await;
    for call in pending.drain(..) {
        let _ = engine.send(&json!({ "callId": call, "output": "[aborted]" }));
    }
}

async fn engine_recv(slot: &mut Option<Engine>) -> Option<Value> {
    match slot.as_mut() {
        Some(engine) => engine.recv().await,
        None => None,
    }
}

impl Engines {
    /// [`Engines::trim`] for the session just started.
    fn trim_later(&self, started: &Session) {
        let key = lock(&self.sessions)
            .iter()
            .find(|(_, session)| std::ptr::eq(Arc::as_ptr(session), started))
            .map(|(key, _)| key.clone());
        if let Some(key) = key {
            self.trim(&key);
        }
    }
}

/// Relays one `sh` request of a cell; resolves to the engine's `callId` and the reply text.
fn shell(
    message: Value,
    parent: &str,
    ctx: &ToolContext,
    host: Arc<dyn Host>,
    pauses: Arc<Mutex<Pauses>>,
    cancel: CancellationToken,
) -> BoxFuture<'static, (Value, String)> {
    let number = message["callId"].clone();
    let present = |name: &str| message.get(name).filter(|value| !value.is_null()).cloned();
    let call = ShCall {
        parent_call_id: parent.to_string(),
        id: format!("{parent}/sh-{}", number.as_u64().unwrap_or_default()),
        command: message["command"].as_str().unwrap_or_default().to_string(),
        cwd: message["cwd"]
            .as_str()
            .map_or_else(|| ctx.cwd.clone(), PathBuf::from),
        timeout_secs: message["timeout"]
            .as_f64()
            .filter(|seconds| *seconds > 0.0)
            .unwrap_or(SH_TIMEOUT_SECS),
        sandbox_permissions: present("sandbox_permissions"),
        justification: present("justification"),
        mode: ctx.mode,
    };
    let ctx = ctx.clone();
    async move {
        host.started(&call);
        let result = run_command(&call, &ctx, host.as_ref(), &pauses, cancel).await;
        let text = match &result {
            Ok(result) => render(result, call.timeout_secs),
            Err(reason) => format!("[not run: {reason}]"),
        };
        let text = host.finished(&call, result.as_ref().ok(), text);
        (number, text)
    }
    .boxed()
}

async fn run_command(
    call: &ShCall,
    ctx: &ToolContext,
    host: &dyn Host,
    pauses: &Mutex<Pauses>,
    cancel: CancellationToken,
) -> Result<CommandResult, String> {
    if call.command.trim().is_empty() {
        return Err("the command is empty".into());
    }
    let mode = if call.asks_for_more() {
        lock(pauses).begin();
        // Cancelled when the cell returns without awaiting the command: the card closes with it.
        let mode = tokio::select! {
            mode = host.escalate(call) => mode,
            () = cancel.cancelled() => Err("aborted before the user answered".to_string()),
        };
        lock(pauses).end();
        mode?
    } else {
        ctx.mode
    };
    let (cwd, writable_roots) = working_directory(&ctx.cwd, &call.cwd, mode)?;
    let request = CommandRequest {
        command: call.command.clone(),
        cwd,
        env: Vec::new(),
        timeout_ms: Some((call.timeout_secs * 1000.0).ceil() as u64),
        writable_roots,
    };
    ctx.runner
        .run(request, mode, cancel, None)
        .await
        .map_err(|error| format!("{error:#}"))
}

/// Where a command runs and what else it may write. As in the shell tool: a runner lets a
/// command write below its working directory under workspace-write, so a cwd outside the task
/// folder would widen the permission to wherever the cell pointed.
fn working_directory(
    root: &Path,
    cwd: &Path,
    mode: PermissionMode,
) -> Result<(PathBuf, Vec<PathBuf>), String> {
    if !cwd.is_dir() {
        return Err(format!("cwd \"{}\" is not a directory", cwd.display()));
    }
    if mode != PermissionMode::WorkspaceWrite {
        return Ok((cwd.to_path_buf(), Vec::new()));
    }
    let real =
        dunce::canonicalize(cwd).map_err(|error| format!("cwd \"{}\": {error}", cwd.display()))?;
    let real_root =
        dunce::canonicalize(root).map_err(|error| format!("\"{}\": {error}", root.display()))?;
    if !real.starts_with(&real_root) {
        return Err(format!(
            "cwd \"{}\" is outside the task folder \"{}\"; omit cwd or choose a folder inside it",
            real.display(),
            real_root.display()
        ));
    }
    let extra = if real == real_root {
        Vec::new()
    } else {
        vec![root.to_path_buf()]
    };
    Ok((real, extra))
}

/// The engine's own `sh` rendering (files.js): the output, then a marker when it failed.
fn render(result: &CommandResult, timeout_secs: f64) -> String {
    let mut text = result.output.replace("\r\n", "\n");
    if result.truncated {
        text = format!("[... earlier output cut ...]\n{text}");
    }
    let marker = if result.aborted {
        Some("[aborted]".to_string())
    } else if result.timed_out {
        Some(format!(
            "[timed out after {timeout_secs} s; process tree ended]"
        ))
    } else {
        match result.exit_code {
            Some(0) => None,
            Some(code) => Some(format!("[exit {code}]")),
            None => Some("[killed]".to_string()),
        }
    };
    if let Some(marker) = marker {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&marker);
    }
    text
}

impl Engine {
    /// Whether the engine's output has ended (it exited between cells).
    pub(crate) fn has_ended(&mut self) -> bool {
        self.output_ended()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendering_follows_the_engine() {
        let result = |output: &str, exit_code, timed_out| CommandResult {
            exit_code,
            output: output.into(),
            timed_out,
            aborted: false,
            truncated: false,
        };
        assert_eq!(
            render(&result("a\r\nb\r\n", Some(0), false), 300.0),
            "a\nb\n"
        );
        assert_eq!(render(&result("no", Some(2), false), 300.0), "no\n[exit 2]");
        assert_eq!(render(&result("", Some(1), false), 300.0), "[exit 1]");
        assert_eq!(
            render(&result("x\n", None, true), 9.0),
            "x\n[timed out after 9 s; process tree ended]"
        );
    }

    #[test]
    fn a_workspace_write_command_stays_inside_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ws");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let (cwd, extra) =
            working_directory(&root, &root.join("sub"), PermissionMode::WorkspaceWrite).unwrap();
        assert!(cwd.ends_with("sub"));
        assert_eq!(extra, vec![root.clone()]);
        let outside =
            working_directory(&root, dir.path(), PermissionMode::WorkspaceWrite).unwrap_err();
        assert!(outside.contains("outside the task folder"), "{outside}");
        // Read-only and full access may look anywhere.
        assert!(working_directory(&root, dir.path(), PermissionMode::ReadOnly).is_ok());
        assert!(
            working_directory(&root, &root.join("missing"), PermissionMode::FullAccess).is_err()
        );
    }
}
