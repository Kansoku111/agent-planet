//! The engines of the tasks, and running one cell: the relay of its commands, its time limit,
//! stopping it, and telling the model when its variables were lost.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ad_core::{
    CancellationToken, CommandRequest, CommandResult, ContentBlock, PermissionMode, ProcessControl,
    ToolContext, ToolOutput,
};
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use serde_json::{Value, json};

use crate::engine::{Engine, STRAY, exit_text};
use crate::locate::{EngineSetup, Locator};
use crate::tool::{ARCHIVE_LIMIT, Host, ShCall};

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
        if note && let Some(ContentBlock::Text { text }) = output.content.first_mut() {
            *text = format!("{CELL_NOTE}\n{text}");
            // The archive reads as the text does, without the clip only.
            if let Some(Value::Object(details)) = output.details.as_mut()
                && let Some(Value::String(archive)) = details.get_mut("archiveText")
            {
                *archive = format!("{CELL_NOTE}\n{archive}");
                if archive.len() > ARCHIVE_LIMIT {
                    details.remove("archiveText");
                    details.insert("archiveIncomplete".into(), Value::Bool(true));
                }
            }
        }
        output
    }

    /// [`Session::cell_inner`], and `ops.recall` of the output when the cell called `recall`,
    /// however it ended (a timeout and a stop too): whoever keeps the results of tool calls must
    /// not keep this one's twice.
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
        let recalls = AtomicU64::new(0);
        let mut output = self
            .cell_inner(
                slot,
                limits,
                code,
                data,
                timeout_secs,
                call_id,
                ctx,
                host,
                cancel,
                &recalls,
            )
            .await;
        let recalls = recalls.load(Ordering::Relaxed);
        if recalls > 0 {
            let mut details = match output.details.take() {
                Some(Value::Object(details)) => details,
                _ => serde_json::Map::new(),
            };
            let mut ops = match details.remove("ops") {
                Some(Value::Object(ops)) => ops,
                _ => serde_json::Map::new(),
            };
            // The engine counts a call that failed its own checks too, so it may be higher.
            let counted = ops.get("recall").and_then(Value::as_u64).unwrap_or(0);
            ops.insert("recall".into(), json!(counted.max(recalls)));
            details.insert("ops".into(), Value::Object(ops));
            output.details = Some(Value::Object(details));
        }
        output
    }

    #[allow(clippy::too_many_arguments)]
    async fn cell_inner(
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
        recalls: &AtomicU64,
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
        // Asked once per cell: a host that keeps results offers `recall` and wants the unclipped
        // output; for any other the message is what it always was.
        let recall_on = host.recall_enabled();
        let watch = host.instruction_watch();
        if let Some(config) = &watch {
            message["instructionWatch"] = config.clone();
        }
        if recall_on {
            message["recall"] = json!(true);
        }
        if let Err(error) = engine.send(&message) {
            lock(&self.flags).stop(false);
            *slot = None;
            return ToolOutput::error(format!(
                "Error: {error:#}; the REPL starts again on the next call"
            ));
        }
        let pauses = Arc::new(Mutex::new(Pauses::default()));
        let images = Arc::new(Mutex::new(ImageSlot::default()));
        let mut relays: FuturesUnordered<Relay> = FuturesUnordered::new();
        // The engine's numbers of the commands and recalls still running.
        let mut pending: Vec<Pending> = Vec::new();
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
                Some((call, reply)) = relays.next(), if !relays.is_empty() => {
                    pending.retain(|open| open.call != call);
                    let Some(engine) = slot.as_ref() else { break };
                    // A closed input shows up as the engine's end below.
                    let _ = engine.send(&reply);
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
                        pending.push(Pending::new(&message["callId"], false));
                        relays.push(shell(message, call_id, ctx, host.clone(), pauses.clone(), commands.clone()));
                    }
                    Some(message) if message["call"] == "recall" => {
                        recalls.fetch_add(1, Ordering::Relaxed);
                        pending.push(Pending::new(&message["callId"], true));
                        relays.push(recall(message, host.clone(), images.clone(), commands.clone()));
                    }
                    Some(message) if message.get(STRAY).is_some() => {
                        if stray.len() < STRAY_LIMIT {
                            stray.push_str(message[STRAY].as_str().unwrap_or_default());
                            stray.push('\n');
                        }
                    }
                    Some(message) if message["id"] == id => {
                        // What the model sees is head + the engine's (clipped) output + tail; the
                        // archive is the same around the unclipped output.
                        let mut head = String::new();
                        let mut cut = false;
                        if !stray.is_empty() {
                            if stray.len() >= STRAY_LIMIT {
                                stray.push_str("[... more cut]\n");
                                cut = true;
                            }
                            head = format!("[written straight to stdout:]\n{stray}");
                        }
                        let mut tail = String::new();
                        if !relays.is_empty() {
                            let running = |recalls: bool| pending.iter().filter(|open| open.recall == recalls).count();
                            let (stopped, stopped_recalls) = (running(false), running(true));
                            commands.cancel();
                            if let Some(engine) = slot.as_ref() {
                                settle(engine, &mut relays, &mut pending).await;
                            }
                            if stopped > 0 {
                                tail.push_str(&format!(
                                    "\n[{stopped} sh command(s) were still running when this call returned, and were stopped; await every sh in the call that starts it]"
                                ));
                            }
                            if stopped_recalls > 0 {
                                tail.push_str(&format!(
                                    "\n[{stopped_recalls} recall call(s) were still running when this call returned, and were stopped; await every recall in the call that starts it]"
                                ));
                            }
                        }
                        // A first write fails before touching the file. Return the
                        // rules even on error, outside the worker's clipped output.
                        if watch.is_some() && let Some(files) = message["instructionFiles"].as_array() {
                            for file in files.iter().filter_map(Value::as_str) {
                                if let Some(added) = host.instructions_for(file) {
                                    tail.push('\n');
                                    tail.push_str(&added);
                                }
                            }
                        }
                        let text = format!("{head}{}{tail}", message["output"].as_str().unwrap_or_default());
                        let mut output = ToolOutput::text(text);
                        output.is_error = message["ok"] != true;
                        // The image a recall.image of the cell fetched, after the text.
                        if let Some(block) = lock(&images).block.take() {
                            output.content.push(block);
                        }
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
                        if recall_on {
                            if let Some(inputs) = message["sources"].as_array().filter(|v| v.len() <= 4) {
                                details.insert("archiveSources".into(), Value::Array(inputs.clone()));
                            }
                            // Only where the text was clipped (the engine sends its unclipped
                            // output only then; the text itself is whole otherwise, so neither
                            // key is set). Whole, or not at all: a bounded copy that stops short
                            // would be taken for the result.
                            let full = message["fullOutput"].as_str();
                            let incomplete = message["fullOutputIncomplete"] == true;
                            if full.is_some() || incomplete || cut {
                                match full.filter(|_| !cut).map(|full| format!("{head}{full}{tail}")) {
                                    Some(archive) if archive.len() <= ARCHIVE_LIMIT => {
                                        details.insert("archiveText".into(), Value::String(archive));
                                    }
                                    _ => {
                                        details.insert("archiveIncomplete".into(), Value::Bool(true));
                                    }
                                }
                            }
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

/// What a cell's command or recall is waiting for: the reply to send for it, and the message
/// to send if it is stopped. The future resolves to the engine's `callId` and the reply.
type Relay = BoxFuture<'static, (Value, Value)>;

/// A command or recall of the cell that has not been answered yet.
struct Pending {
    call: Value,
    recall: bool,
}

impl Pending {
    fn new(call: &Value, recall: bool) -> Self {
        Self {
            call: call.clone(),
            recall,
        }
    }

    /// The reply of one stopped before it ended: the text `[aborted]`, for a recall too.
    fn aborted(&self) -> Value {
        json!({ "callId": self.call, "ok": true, "output": "[aborted]" })
    }
}

/// The commands of a cell that returned without awaiting them: they were cancelled, so each
/// finishes as aborted (its item closes too), and the engine hears so, or its promise would
/// never settle and a later `await` on it would hang the call to its time limit. Recalls too.
async fn settle(engine: &Engine, relays: &mut FuturesUnordered<Relay>, pending: &mut Vec<Pending>) {
    let _ = tokio::time::timeout(SETTLE_WITHIN, async {
        while let Some((call, reply)) = relays.next().await {
            pending.retain(|open| open.call != call);
            let _ = engine.send(&reply);
        }
    })
    .await;
    for open in pending.drain(..) {
        let _ = engine.send(&open.aborted());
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

/// Relays one `sh` request of a cell; resolves to the engine's `callId` and the reply.
fn shell(
    message: Value,
    parent: &str,
    ctx: &ToolContext,
    host: Arc<dyn Host>,
    pauses: Arc<Mutex<Pauses>>,
    cancel: CancellationToken,
) -> Relay {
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
        let exit = result
            .as_ref()
            .ok()
            .filter(|r| !r.aborted && !r.timed_out)
            .and_then(|r| r.exit_code);
        let reply = json!({ "callId": number, "output": text, "exitCode": exit });
        (number, reply)
    }
    .boxed()
}

/// The image a cell's `recall.image` fetched: kept here and added to the cell's result, so its
/// data never passes through JavaScript. One per cell; `reserved` also covers a fetch in flight.
#[derive(Default)]
struct ImageSlot {
    reserved: bool,
    block: Option<ContentBlock>,
}

/// The longest image (base64 characters) added to a result, a little over what providers take.
const IMAGE_LIMIT: usize = 16 * 1024 * 1024;

/// Relays one `recall` request of a cell; resolves to the engine's `callId` and the reply:
/// `ok: false` and the reason where the cell's call has to throw.
fn recall(
    message: Value,
    host: Arc<dyn Host>,
    images: Arc<Mutex<ImageSlot>>,
    cancel: CancellationToken,
) -> Relay {
    let number = message["callId"].clone();
    async move {
        let reply = match recall_call(&message, host.as_ref(), &images, cancel).await {
            Ok(text) => json!({ "callId": number, "ok": true, "output": text }),
            Err(reason) => json!({ "callId": number, "ok": false, "output": reason }),
        };
        (number, reply)
    }
    .boxed()
}

/// The host's arguments for a recall, from what the engine sent: only the known fields, each
/// checked again here (the engine checks them for the cell's sake; this is the host's guard).
fn recall_args(message: &Value) -> Result<Value, String> {
    let action = message["action"]
        .as_str()
        .filter(|action| ["search", "errors", "read", "image"].contains(action))
        .ok_or("recall: unknown action")?;
    let mut args = json!({ "action": action });
    for key in ["query", "id"] {
        match &message[key] {
            Value::Null => {}
            Value::String(text) => args[key] = json!(text),
            _ => return Err(format!("recall: {key} must be a string")),
        }
    }
    for (key, min) in [("from", 1), ("count", 1), ("index", 1), ("offset", 0)] {
        match &message[key] {
            Value::Null => {}
            value => match value.as_u64().filter(|number| *number >= min) {
                Some(number) => args[key] = json!(number),
                None => return Err(format!("recall: {key} must be an integer of {min} or more")),
            },
        }
    }
    if matches!(action, "read" | "image") && args["id"].as_str().is_none_or(str::is_empty) {
        return Err(format!("recall: {action} needs the id of a result"));
    }
    Ok(args)
}

fn recall_text(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn recall_call(
    message: &Value,
    host: &dyn Host,
    images: &Mutex<ImageSlot>,
    cancel: CancellationToken,
) -> Result<String, String> {
    let args = recall_args(message)?;
    if !host.recall_enabled() {
        return Err("recall is not available in this task".into());
    }
    let wants_image = args["action"] == "image";
    if wants_image {
        let mut slot = lock(images);
        if slot.reserved {
            return Err("a call adds one image at most, and this one has it; ask for the next image in another js call".into());
        }
        slot.reserved = true;
    }
    let release = || {
        if wants_image {
            lock(images).reserved = false;
        }
    };
    let result = tokio::select! {
        result = host.recall(args) => result,
        // As a command stopped with its cell: a text, so that a recall nobody awaits does not
        // surface as an unhandled rejection in the next call.
        () = cancel.cancelled() => {
            release();
            return Ok("[aborted]".into());
        }
    };
    let failed = |reason: String| -> Result<String, String> {
        release();
        Err(if reason.trim().is_empty() {
            "recall failed".to_string()
        } else {
            reason
        })
    };
    let output = match result {
        Ok(output) if output.is_error => return failed(recall_text(&output)),
        Ok(output) => output,
        Err(reason) => return failed(reason),
    };
    let mut text = recall_text(&output);
    if wants_image {
        let image = output.content.iter().find_map(|block| match block {
            ContentBlock::Image { data, .. } => (data.len() <= IMAGE_LIMIT).then(|| block.clone()),
            _ => None,
        });
        match image {
            Some(block) => {
                lock(images).block = Some(block);
                if text.trim().is_empty() {
                    text = "[the image is added to this call's result]".into();
                }
            }
            None if output
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. })) =>
            {
                return failed("the image is too large to add".into());
            }
            None => release(),
        }
    }
    Ok(text)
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
