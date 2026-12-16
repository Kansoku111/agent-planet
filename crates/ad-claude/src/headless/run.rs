//! One run of `claude -p`: what its events do to the turn, when its input closes and how the
//! turn ends. It does no I/O and takes the time as an argument, so the waits can be tested.
//!
//! Messages go in on stdin as stream-json lines, and stdin stays open while the turn runs, so
//! one can be added to it: Claude Code reads it at the next step of the work or, with no step
//! left, as a turn of its own right after. `--replay-user-messages` gives a message back by
//! its uuid when Claude Code takes it, which is how the turn knows it arrived.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::Cli;
use super::events::{self, ResultUsage, clip};
use crate::speed::{Speed, SpeedMeter};
use crate::transcript::{
    BackgroundWork, Item, ToolStatus, Turn, TurnError, TurnStatus, spends_elsewhere,
};
use crate::usage::{Pricer, SavedScore, Score, TurnUsage, response_usage};

/// Saved with a turn the app's own end cut off.
pub(super) const CUT_OFF: &str = "Agent Planet が終了したため、作業が途中で止まりました。";

/// How long a run waits before it closes Claude Code's input.
#[derive(Debug, Clone, Copy)]
pub struct Waits {
    /// After the answer, for a message handed over that Claude Code has not taken yet.
    pub steer_grace: Duration,
    /// After the answer, for commands still running in the background (Bash
    /// `run_in_background`, Monitor): Claude Code goes on by itself when they end, as long as
    /// its input stays open.
    pub background: Duration,
    /// The same, when only watches (Monitor) are left. A watch often outlives what it
    /// watched (`tail -F` never ends by itself), which would hold the report back until
    /// the watch expires. Each event of a watch starts a turn and this wait anew.
    pub watch: Duration,
    /// Once nothing runs in the background after the answer, for that turn of its own.
    pub wake_grace: Duration,
}

impl Default for Waits {
    fn default() -> Waits {
        Waits {
            steer_grace: Duration::from_secs(15),
            background: Duration::from_secs(2 * 60 * 60),
            watch: Duration::from_secs(5 * 60),
            wake_grace: Duration::from_secs(30),
        }
    }
}

/// One line for stdin. A message with a uuid is given back when Claude Code takes it.
pub(super) fn user_line(content: &Value, uuid: Option<&str>) -> String {
    let mut line = json!({ "type": "user", "message": { "role": "user", "content": content },
        "parent_tool_use_id": null, "session_id": "" });
    if let Some(uuid) = uuid {
        line["uuid"] = uuid.into();
    }
    format!("{line}\n")
}

/// Asks Claude Code to end a background task. Closing the input alone does not end a run
/// with a watch armed, and this wakes no turn.
fn stop_task_line(task: &str) -> String {
    let line = json!({ "type": "control_request", "request_id": Uuid::new_v4().to_string(),
        "request": { "subtype": "stop_task", "task_id": task } });
    format!("{line}\n")
}

/// AGY's line for stdin.
pub(super) fn agy_line(content: &Value) -> String {
    let line = json!({ "event": "user", "message": { "role": "user", "content": content } });
    format!("{line}\n")
}

/// What an event asks of the caller.
#[derive(Debug, Default)]
pub(super) struct Effects {
    pub turn_changed: bool,
    /// What the turn waits for in the background is not what it was.
    pub waiting_changed: bool,
    /// Claude Code started: its session exists from now on.
    pub started: bool,
    pub model_in_use: Option<String>,
    /// The conversation AGY named, which later runs resume.
    pub conversation: Option<String>,
    pub close_input: bool,
    pub rate_limits: Option<Value>,
    /// The run broke a limit it was started with: its process is stopped.
    pub stop: bool,
}

/// How a run came to its end.
pub(super) enum Ended {
    /// The check before the start refused it.
    Refused(String),
    /// The app is closing.
    Closing,
    Stopped,
    NotStarted(String),
    Exited {
        code: Option<i32>,
        stderr: String,
    },
}

/// How a turn ended: what is told to whoever waits for it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub status: TurnStatus,
    /// The reply: what the result says, else the last text of the turn.
    pub text: String,
    pub error: Option<String>,
    /// The tool calls Claude Code denied, as nobody was there to allow them.
    pub denials: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResultUsage>,
}

struct Steer {
    uuid: String,
    text: String,
    taken: bool,
}

/// The usage of one reply, refined as the stream reports it.
struct Response {
    id: String,
    model: Option<Value>,
    raw: Map<String, Value>,
    /// The output count of the stream; assistant messages can still carry an earlier one.
    output: Option<u64>,
    usage: TurnUsage,
    saved: SavedScore,
}

pub(super) struct Run {
    pub turn: Turn,
    pub stopping: bool,
    cli: Cli,
    waits: Waits,
    /// In the order added.
    steers: Vec<Steer>,
    result: Option<Value>,
    denials: Vec<Value>,
    /// There is a result, and Claude Code has not started a turn of its own since.
    answered: bool,
    /// Commands running in the background, by task ID.
    background: Vec<(String, BackgroundWork)>,
    cut_off_background: Vec<String>,
    /// Monitor calls, and the task IDs of the watches among the background tasks.
    monitor_calls: HashSet<String>,
    watches: HashSet<String>,
    /// How long the wait for the background that now runs is.
    waited: Duration,
    /// Lines for stdin that end what the wait gave up on.
    stops: Vec<String>,
    /// What is reported: the replies since the last turn that did work.
    reply: String,
    /// The turn now running did work: its reply stands on its own.
    worked: bool,
    /// The turn now running took a message, and how much of `reply` no later turn replaces:
    /// what was answered before a message and the answer to it were each asked for.
    asked: bool,
    sealed: usize,
    responses: Vec<Response>,
    streaming: Option<String>,
    /// Calls whose own replies are not in this stream.
    elsewhere: HashSet<String>,
    input_open: bool,
    speed: SpeedMeter,
    steer_until: Option<Instant>,
    background_until: Option<Instant>,
    wake_until: Option<Instant>,
    /// AGY's model, which its usage is of.
    agy_model: Option<String>,
    /// AGY's steps whose usage is counted.
    agy_counted: HashSet<i64>,
    /// The conversation AGY named at its start, kept until it takes the prompt.
    agy_conversation: Option<String>,
    agy_started: bool,
    /// A read-only AGY worker: only [`crate::agy::READ_TOOLS`] may succeed.
    pub agy_read_only: bool,
    /// The tool a read-only AGY worker ran anyway.
    agy_breach: Option<String>,
    /// The turn's time breakdown, from the moments its events arrived (and AGY's own step
    /// durations where it gives them).
    timing: Timing,
}

/// Time breakdown of one headless turn. The CLI gives no timestamps of its own (AGY's
/// stream-json carries step durations, which win where present), so times are event arrival.
/// Only boundaries are read: turn start, a reply's first output, its end, and tool start/end.
/// Deltas reuse the `now` already read for the speed meter and never take a new clock.
#[derive(Debug)]
struct Timing {
    /// When the model request now awaited began: the turn start, or the end of the last
    /// reply/tool. A response that streams no deltas (a step reporting only its duration)
    /// contributes no TTFT of its own.
    request_start: Instant,
    awaiting_output: bool,
    ttft: Duration,
    generation: Duration,
    /// First output and latest text/thought delta of the reply now streaming.
    reply_start: Option<Instant>,
    last_output: Option<Instant>,
    /// Calls running now, calls already closed, and the spans of finished calls.
    open_tools: HashMap<String, Instant>,
    done_tools: HashSet<String>,
    tool_spans: Vec<(Instant, Instant)>,
    requests: u32,
}

impl Timing {
    fn new(started: Instant) -> Timing {
        Timing {
            request_start: started,
            awaiting_output: true,
            ttft: Duration::ZERO,
            generation: Duration::ZERO,
            reply_start: None,
            last_output: None,
            open_tools: HashMap::new(),
            done_tools: HashSet::new(),
            tool_spans: Vec::new(),
            requests: 0,
        }
    }

    /// An output of the current reply arrived: its first (text, thinking or tool call),
    /// or a later delta/streamed block.
    fn output(&mut self, now: Instant) {
        if self.awaiting_output {
            self.ttft += now.saturating_duration_since(self.request_start);
            self.awaiting_output = false;
        }
        self.reply_start.get_or_insert(now);
        self.last_output = Some(now);
    }

    /// The reply's stream ended (`message_stop`, or the result when it was cut short).
    fn end_reply(&mut self, now: Instant) {
        if let Some(start) = self.reply_start.take() {
            self.generation += now.saturating_duration_since(start);
        }
        self.last_output = None;
        self.request_start = now;
        self.awaiting_output = true;
    }

    /// The reply ended with the CLI's own measurement (AGY's `duration_seconds`).
    fn end_reply_measured(&mut self, duration_ms: u64, now: Instant) {
        self.generation += Duration::from_millis(duration_ms);
        self.reply_start = None;
        self.last_output = None;
        self.request_start = now;
        self.awaiting_output = true;
    }

    fn tool_start(&mut self, id: &str, now: Instant) {
        self.open_tools.entry(id.to_string()).or_insert(now);
    }

    /// A tool finished. `measured_ms` is the CLI's own duration when it gave one; that span
    /// is placed just before the notification, and parallel calls are merged as a union.
    fn tool_done(&mut self, id: &str, now: Instant, measured_ms: Option<u64>) {
        if !self.done_tools.insert(id.to_string()) {
            return;
        }
        let open = self.open_tools.remove(id);
        let (start, end) = match measured_ms {
            Some(ms) => (
                now.checked_sub(Duration::from_millis(ms)).unwrap_or(now),
                now,
            ),
            None => {
                let start = open.unwrap_or(now);
                (start, now.max(start))
            }
        };
        self.tool_spans.push((start, end));
        // The next model request can begin once nothing runs.
        if self.open_tools.is_empty() {
            self.request_start = now;
            self.awaiting_output = true;
        }
    }

    fn snapshot(&mut self, at: Instant, usage_requests: u32) -> Option<ad_core::TurnTiming> {
        if let Some(start) = self.reply_start.take() {
            let end = self.last_output.unwrap_or(at).max(start);
            self.generation += end.saturating_duration_since(start);
        }
        let open: Vec<Instant> = self.open_tools.drain().map(|(_, start)| start).collect();
        for start in open {
            self.tool_spans.push((start, at.max(start)));
        }
        let tools_ms = union_ms(&mut self.tool_spans);
        let requests = if self.requests > 0 {
            self.requests
        } else {
            usage_requests
        };
        let ms = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let (ttft_ms, generation_ms) = (ms(self.ttft), ms(self.generation));
        if ttft_ms == 0 && generation_ms == 0 && tools_ms == 0 && requests == 0 {
            return None;
        }
        Some(ad_core::TurnTiming {
            ttft_ms,
            generation_ms,
            tools_ms,
            retry_ms: 0,
            requests,
            retries: 0,
        })
    }
}

/// The summed length of spans, overlapping ones counted once (tools run in parallel).
fn union_ms(spans: &mut Vec<(Instant, Instant)>) -> u64 {
    spans.retain(|(start, end)| end > start);
    spans.sort_by_key(|(start, _)| *start);
    let mut total = Duration::ZERO;
    let mut current: Option<(Instant, Instant)> = None;
    for (start, end) in spans.drain(..) {
        match &mut current {
            Some((_, current_end)) if start <= *current_end => {
                *current_end = (*current_end).max(end);
            }
            Some((current_start, current_end)) => {
                total += current_end.saturating_duration_since(*current_start);
                current = Some((start, end));
            }
            None => current = Some((start, end)),
        }
    }
    if let Some((start, end)) = current {
        total += end.saturating_duration_since(start);
    }
    u64::try_from(total.as_millis()).unwrap_or(u64::MAX)
}

impl Run {
    pub fn new(turn: Turn, waits: Waits, cli: Cli) -> Run {
        Run {
            turn,
            stopping: false,
            cli,
            waits,
            steers: Vec::new(),
            result: None,
            denials: Vec::new(),
            answered: false,
            background: Vec::new(),
            cut_off_background: Vec::new(),
            monitor_calls: HashSet::new(),
            watches: HashSet::new(),
            waited: waits.background,
            stops: Vec::new(),
            reply: String::new(),
            worked: false,
            asked: false,
            sealed: 0,
            responses: Vec::new(),
            streaming: None,
            elsewhere: HashSet::new(),
            input_open: true,
            speed: SpeedMeter::default(),
            steer_until: None,
            background_until: None,
            wake_until: None,
            agy_model: None,
            agy_counted: HashSet::new(),
            agy_conversation: None,
            agy_started: false,
            agy_read_only: false,
            agy_breach: None,
            timing: Timing::new(Instant::now()),
        }
    }

    /// The line that adds a message to this turn; None when it can no longer take one.
    pub fn steer(&mut self, text: &str) -> Option<String> {
        if self.cli == Cli::Agy || !self.input_open || self.stopping || text.trim().is_empty() {
            return None;
        }
        let uuid = Uuid::new_v4().to_string();
        let line = user_line(&text.into(), Some(&uuid));
        self.steers.push(Steer {
            uuid,
            text: text.to_string(),
            taken: false,
        });
        Some(line)
    }

    /// The user or the app ends the turn: what has arrived is what its speed is of.
    pub fn stop(&mut self) {
        self.stopping = true;
        self.speed.pause(false);
    }

    /// When [`Run::on_time`] has something to do.
    pub fn deadline(&self) -> Option<Instant> {
        [
            self.steer_until,
            self.background_until,
            self.wake_until,
            self.speed.tick_at(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// True when the input is to be closed now.
    pub fn on_time(&mut self, now: Instant) -> bool {
        self.speed.tick(now);
        let due = |until: Option<Instant>| until.is_some_and(|until| until <= now);
        if due(self.background_until) {
            self.cut_off_background = labels(&self.background);
            self.stops = self
                .background
                .iter()
                .map(|(task, _)| stop_task_line(task))
                .collect();
            return self.close();
        }
        if due(self.wake_until) {
            self.wake_until = None;
            return self.answered(now);
        }
        if due(self.steer_until) {
            return self.close();
        }
        false
    }

    /// What to write before the input closes.
    pub fn take_stops(&mut self) -> Vec<String> {
        std::mem::take(&mut self.stops)
    }

    fn only_watched(&self) -> bool {
        self.background
            .iter()
            .all(|(task, _)| self.watches.contains(task))
    }

    fn wait_for_background(&mut self, now: Instant) {
        self.waited = if self.only_watched() {
            self.waits.watch.min(self.waits.background)
        } else {
            self.waits.background
        };
        self.background_until = Some(now + self.waited);
    }

    fn clear_waits(&mut self) {
        self.steer_until = None;
        self.background_until = None;
        self.wake_until = None;
    }

    /// True the first time.
    fn close(&mut self) -> bool {
        self.clear_waits();
        std::mem::replace(&mut self.input_open, false)
    }

    /// The turn answered: the input closes, unless something is still to come.
    fn answered(&mut self, now: Instant) -> bool {
        self.steer_until = None;
        self.answered = true;
        if !self.input_open {
            return false;
        }
        if !self.background.is_empty() {
            self.wait_for_background(now);
            return false;
        }
        if self.steers.iter().all(|steer| steer.taken) {
            return self.close();
        }
        self.steer_until = Some(now + self.waits.steer_grace);
        false
    }

    /// Notes on the turn what it waits for behind its answer. True when that changed.
    fn note_waiting(&mut self) -> bool {
        let waiting: Vec<BackgroundWork> = if self.answered {
            self.background
                .iter()
                .map(|(_, work)| work.clone())
                .collect()
        } else {
            Vec::new()
        };
        let changed = waiting != self.turn.background;
        self.turn.background = waiting;
        changed
    }

    /// `background_tasks_changed` lists everything that runs in the background.
    fn on_background(&mut self, tasks: &Value, now_ms: i64, now: Instant) {
        let before = std::mem::take(&mut self.background);
        self.background = tasks
            .as_array()
            .into_iter()
            .flatten()
            .filter(|task| task.is_object())
            .inspect(|task| {
                // A Monitor of a command is a `local_bash` like any other: see task_started.
                let kind = task["task_type"].as_str().unwrap_or("");
                if kind.starts_with("monitor") {
                    let id = task["task_id"].as_str().unwrap_or("");
                    self.watches.insert(id.to_string());
                }
            })
            .map(|task| {
                let text = |name: &str| task[name].as_str();
                let id = text("task_id").unwrap_or("");
                let label = text("description")
                    .or_else(|| text("task_type"))
                    .filter(|label| !label.is_empty())
                    .unwrap_or("名前なし");
                let known = before.iter().find(|(known, _)| known == id);
                let work = BackgroundWork {
                    label: label.to_string(),
                    since: known.map_or(now_ms, |(_, work)| work.since),
                };
                (id.to_string(), work)
            })
            .collect();
        if !self.answered || !self.input_open {
            return;
        }
        if !self.background.is_empty() {
            // A command ended without a turn of its own and left only watches.
            let soon = now + self.waits.watch;
            if self.only_watched() && self.background_until.is_none_or(|until| until > soon) {
                self.wait_for_background(now);
            }
            return;
        }
        // The last one ended after the answer: Claude Code goes on by itself; if it does
        // not, the turn is over.
        self.background_until = None;
        self.wake_until = Some(now + self.waits.wake_grace);
    }

    fn record_usage(
        &mut self,
        id: &str,
        message: &Value,
        output: Option<u64>,
        pricer: &dyn Pricer,
    ) {
        let Some(raw) = message["usage"].as_object() else {
            return;
        };
        if id.is_empty() {
            return;
        }
        let at = self.responses.iter().position(|response| response.id == id);
        let previous = at.map(|at| &self.responses[at]);
        let model = message
            .get("model")
            .cloned()
            .or_else(|| previous.and_then(|previous| previous.model.clone()));
        let output = output.or_else(|| previous.and_then(|previous| previous.output));
        let mut merged = previous.map_or_else(Map::new, |previous| previous.raw.clone());
        merged.extend(raw.clone());
        if let Some(output) = output {
            merged.insert("output_tokens".into(), output.into());
        }
        let scored = response_usage(
            &json!({ "model": model, "usage": merged }),
            pricer,
            previous.map(|previous| &previous.saved),
        );
        let Some((usage, saved)) = scored else {
            return;
        };
        let response = Response {
            id: id.to_string(),
            model,
            raw: merged,
            output,
            usage,
            saved,
        };
        match at {
            Some(at) => self.responses[at] = response,
            None => self.responses.push(response),
        }
        let mut total = TurnUsage::default();
        for response in &self.responses {
            total.add(&response.usage);
        }
        self.turn.usage = Some(total);
    }

    /// Notes the speed to show on the turn. Some(it) when it changed.
    pub fn speed_changed(&mut self) -> Option<Option<Speed>> {
        let shown = self.speed.shown();
        (shown != self.turn.output_speed.as_ref()).then(|| {
            self.turn.output_speed = shown.cloned();
            self.turn.output_speed.clone()
        })
    }

    /// The time breakdown reads the stream's boundaries: a message start is a request, its
    /// first text/thinking delta or tool call is its first output, and message_stop its end.
    /// Deltas only reuse the `now` already read, never a new clock.
    fn time_stream(&mut self, part: &Value, now: Instant) {
        match part["type"].as_str() {
            Some("message_start") => self.timing.requests += 1,
            Some("content_block_start") if part["content_block"]["type"] == "tool_use" => {
                self.timing.output(now);
            }
            Some("content_block_delta") => {
                let delta = &part["delta"];
                let text = match delta["type"].as_str() {
                    Some("text_delta") => delta["text"].as_str(),
                    Some("thinking_delta") => delta["thinking"].as_str(),
                    Some("input_json_delta") => delta["partial_json"].as_str(),
                    _ => None,
                };
                if text.is_some_and(|text| !text.is_empty()) {
                    self.timing.output(now);
                }
            }
            Some("message_stop") => self.timing.end_reply(now),
            _ => {}
        }
    }

    /// The text and thinking of the reply give its speed. Tool arguments are not shown, so a
    /// reply that calls a tool leaves none.
    fn measure(&mut self, part: &Value, now: Instant) {
        if self.stopping {
            return;
        }
        match (part["type"].as_str(), part["delta"]["type"].as_str()) {
            (Some("message_start"), _) => self.speed.start(),
            (Some("content_block_delta"), Some(kind @ ("text_delta" | "thinking_delta"))) => {
                let field = kind.trim_end_matches("_delta");
                if let Some(text) = part["delta"][field].as_str() {
                    self.speed.push(now, text);
                }
            }
            (Some("content_block_delta"), Some("input_json_delta")) => self.speed.pause(true),
            (Some("content_block_start"), _) if part["content_block"]["type"] == "tool_use" => {
                self.speed.pause(true);
            }
            (Some("message_stop"), _) => self.speed.pause(false),
            _ => {}
        }
    }

    /// Usage in the stream is cumulative; `message_start` says which reply it refines. The
    /// transcript comes only from whole assistant messages, never from these parts.
    fn on_stream(&mut self, part: &Value, pricer: &dyn Pricer) {
        match part["type"].as_str() {
            Some("message_start") => {
                let message = &part["message"];
                self.streaming = message["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .map(str::to_string);
                if let Some(id) = self.streaming.clone() {
                    self.record_usage(&id, message, None, pricer);
                }
            }
            Some("message_delta") => {
                let known = self
                    .streaming
                    .clone()
                    .filter(|id| self.responses.iter().any(|response| &response.id == id));
                if let (Some(id), Some(output)) = (known, part["usage"]["output_tokens"].as_u64()) {
                    let message = json!({ "usage": { "output_tokens": output } });
                    self.record_usage(&id, &message, Some(output), pricer);
                }
            }
            Some("message_stop") => self.streaming = None,
            _ => {}
        }
    }

    /// A turn that only answers a notice ("the watch expired") adds to the report before
    /// it instead of taking its place.
    fn keep_reply(&mut self, said: &str) {
        let worked = std::mem::take(&mut self.worked);
        let asked = std::mem::take(&mut self.asked);
        if said.is_empty() {
            return;
        }
        if worked {
            self.reply.truncate(self.sealed);
        }
        if !self.reply.is_empty() {
            self.reply.push_str("\n\n");
        }
        self.reply.push_str(said);
        if asked {
            self.sealed = self.reply.len();
        }
    }

    fn on_result(&mut self, event: &Value, now: Instant) -> bool {
        // A reply cut off before its message_stop counts up to here.
        self.timing.end_reply(now);
        self.streaming = None;
        self.result = Some(event.clone());
        self.keep_reply(event["result"].as_str().unwrap_or(""));
        // Without usage on the replies, the result's own totals are all there is.
        if self.responses.is_empty()
            && let Some(usage) = events::result_usage(event)
        {
            let models = event["modelUsage"].as_object().into_iter().flatten();
            self.turn.usage = Some(TurnUsage {
                requests: event["num_turns"].as_i64().unwrap_or(1),
                input: usage.input,
                output: usage.output,
                cache_read: usage.cache_read,
                cache_write: usage.cache_write,
                reasoning: 0,
                cost: None,
                models: models
                    .map(|(model, _)| format!("anthropic/{model}"))
                    .collect(),
                score: Score::from_usd(usage.cost_usd),
            });
        }
        if let Some(denied) = event["permission_denials"].as_array() {
            self.denials.extend(denied.iter().cloned());
        }
        self.answered(now)
    }

    /// One line of Claude Code's output.
    pub fn on_event(
        &mut self,
        event: &Value,
        pricer: &dyn Pricer,
        now_ms: i64,
        now: Instant,
    ) -> Effects {
        let mut effects = self.read_event(event, pricer, now_ms, now);
        if self.note_waiting() {
            effects.turn_changed = true;
            effects.waiting_changed = true;
        }
        effects
    }

    fn read_event(
        &mut self,
        event: &Value,
        pricer: &dyn Pricer,
        now_ms: i64,
        now: Instant,
    ) -> Effects {
        if self.cli == Cli::Agy {
            return self.on_agy_event(event, pricer, now_ms, now);
        }
        let mut effects = Effects::default();
        // A subagent's own stream and replies are not this turn's model.
        let nested = event["parent_tool_use_id"].is_string();
        match (event["type"].as_str(), event["subtype"].as_str()) {
            (Some("stream_event"), _) => {
                if !nested {
                    self.on_stream(&event["event"], pricer);
                    self.measure(&event["event"], now);
                    self.time_stream(&event["event"], now);
                }
                return effects;
            }
            (Some("system"), Some("init")) => {
                effects.started = true;
                effects.model_in_use = event["model"].as_str().map(str::to_string);
                // A turn of its own (a background command ended, or it took a message):
                // its answer is awaited again.
                self.answered = false;
                self.clear_waits();
                return effects;
            }
            (Some("system"), Some("task_started")) => {
                if let (Some(task), Some(call)) =
                    (event["task_id"].as_str(), event["tool_use_id"].as_str())
                    && self.monitor_calls.contains(call)
                {
                    self.watches.insert(task.to_string());
                }
                return effects;
            }
            (Some("system"), Some("background_tasks_changed")) => {
                self.on_background(&event["tasks"], now_ms, now);
                return effects;
            }
            (Some("result"), _) => {
                self.speed.pause(false);
                effects.close_input = self.on_result(event, now);
                return effects;
            }
            (Some("rate_limit_event"), _) => {
                effects.rate_limits = events::rate_limits(&event["rate_limit_info"], now_ms);
                return effects;
            }
            _ => {}
        }
        if event["type"] == "assistant" && !nested {
            let message = &event["message"];
            for block in message["content"].as_array().into_iter().flatten() {
                if block["type"] != "tool_use" {
                    continue;
                }
                let name = block["name"].as_str().unwrap_or("");
                // Looking after watches is not work whose reply replaces the report.
                self.worked |= !matches!(name, "Monitor" | "TaskStop" | "ToolSearch");
                let Some(id) = block["id"].as_str() else {
                    continue;
                };
                if self.timing.open_tools.contains_key(id) || self.timing.done_tools.contains(id) {
                    // Already timed when it was first seen.
                } else {
                    self.timing.tool_start(id, now);
                }
                if name == "Monitor" {
                    self.monitor_calls.insert(id.to_string());
                }
                if spends_elsewhere(name) {
                    self.elsewhere.insert(id.to_string());
                }
            }
            let id = message["id"].as_str().or_else(|| event["uuid"].as_str());
            if let Some(id) = id {
                self.record_usage(id, message, None, pricer);
            }
        }
        // A message added to the turn, given back as Claude Code takes it.
        if event["type"] == "user"
            && event["isReplay"] == true
            && let Some(steer) = self
                .steers
                .iter_mut()
                .find(|steer| event["uuid"] == steer.uuid.as_str())
        {
            if !steer.taken {
                steer.taken = true;
                self.asked = true;
                self.sealed = self.reply.len();
                self.turn.items.push(Item::Steer {
                    id: steer.uuid.clone(),
                    text: steer.text.clone(),
                    images: Vec::new(),
                    at: now_ms,
                });
                effects.turn_changed = true;
            }
            return effects;
        }
        if event["type"] == "user" {
            for block in event["message"]["content"].as_array().into_iter().flatten() {
                if block["type"] == "tool_result"
                    && let Some(id) = block["tool_use_id"].as_str()
                {
                    self.timing.tool_done(id, now, None);
                }
            }
        }
        effects.turn_changed = events::apply_event(&mut self.turn, event, now_ms);
        effects
    }

    /// Ends the turn. `before` is the session's score up to the turn; `now` is when it ended
    /// (for parts still running).
    pub fn finish(
        mut self,
        ended: Ended,
        before: Score,
        now_ms: i64,
        now: Instant,
    ) -> (Turn, Report) {
        // A message Claude Code never took is said so in the turn, not dropped quietly.
        for steer in self.steers.iter().filter(|steer| !steer.taken) {
            self.turn.items.push(Item::Notice {
                id: steer.uuid.clone(),
                level: "warning",
                text: format!(
                    "作業中に送ったメッセージは {} に届きませんでした: {}",
                    self.cli.name(),
                    clip(&steer.text, 200)
                ),
            });
        }
        if !self.responses.is_empty()
            && !self.elsewhere.is_empty()
            && let Some(usage) = &mut self.turn.usage
        {
            usage.score.unpriced += i64::try_from(self.elsewhere.len()).unwrap_or(i64::MAX);
        }
        let mut report = self.report(ended);
        for item in &mut self.turn.items {
            if let Item::Tool { status, .. } = item
                && *status == ToolStatus::InProgress
            {
                *status = if report.status == TurnStatus::Done {
                    ToolStatus::Completed
                } else {
                    ToolStatus::Failed
                };
            }
        }
        let speed = self.speed.finish();
        let usage_requests = self
            .turn
            .usage
            .as_ref()
            .map_or(0, |usage| u32::try_from(usage.requests.max(0)).unwrap_or(0));
        let timing = self.timing.snapshot(now, usage_requests);
        let mut turn = self.turn;
        turn.background.clear();
        turn.output_speed = speed;
        turn.timing = timing;
        turn.status = report.status;
        turn.ended_at = Some(now_ms);
        turn.stop_reason = match (report.status, &self.result) {
            (TurnStatus::Done, Some(result)) => result["stop_reason"].as_str().map(str::to_string),
            _ => None,
        };
        turn.error = report.error.clone().map(|message| TurnError { message });
        // Unknown usage is never free.
        let used = turn
            .usage
            .as_ref()
            .map_or(Score::UNKNOWN, |usage| usage.score);
        turn.total_score = Some(before.plus(used));
        if report.text.is_empty() {
            let last = turn.items.iter().rev().find_map(|item| match item {
                Item::Agent { text, .. } => Some(text.clone()),
                _ => None,
            });
            report.text = last.unwrap_or_default();
        }
        (turn, report)
    }

    /// Claude Code answered, and only what runs behind it is left.
    fn answer_stands(&self) -> bool {
        self.cli == Cli::Claude
            && self.answered
            && self
                .result
                .as_ref()
                .is_some_and(|result| result["is_error"] != true)
    }

    fn report(&mut self, ended: Ended) -> Report {
        let failed = |message: String| Report {
            status: TurnStatus::Error,
            text: String::new(),
            error: Some(message),
            denials: Vec::new(),
            usage: None,
        };
        if let Some(tool) = self.agy_breach.take() {
            return failed(format!(
                "読み取り専用の Antigravity がツール「{tool}」を使ったため止めました。読み取り専用の制限が効いていない可能性があります。"
            ));
        }
        // The wait for the background was ended from outside: said beside the answer.
        let mut left_behind = Vec::new();
        let (code, stderr, not_started) = match ended {
            Ended::Refused(refusal) => return failed(refusal),
            // A stop or the app's end then takes nothing from the answer.
            Ended::Stopped | Ended::Closing if self.answer_stands() => {
                left_behind = std::mem::take(&mut self.background);
                (None, String::new(), None)
            }
            // Nobody hears of it before the next start.
            Ended::Closing => return failed(CUT_OFF.to_string()),
            Ended::Stopped => {
                return Report {
                    status: TurnStatus::Cancelled,
                    error: None,
                    ..failed(String::new())
                };
            }
            Ended::NotStarted(error) => (None, String::new(), Some(error)),
            Ended::Exited { code, stderr } => (code, stderr, None),
        };
        // An answer from before a later turn that then crashed is not how the run ended.
        // AGY's success counts only if it also exits cleanly.
        let result = self
            .result
            .as_ref()
            .filter(|_| self.answered || code == Some(0))
            .filter(|result| self.cli != Cli::Agy || code == Some(0) || result["is_error"] == true);
        let usage = result.and_then(events::result_usage);
        let denials = std::mem::take(&mut self.denials);
        if result.is_some_and(|result| result["is_error"] != true) {
            let mut text = std::mem::take(&mut self.reply);
            if !self.cut_off_background.is_empty() {
                let minutes = (self.waited.as_secs() + 30) / 60;
                text.push_str(&format!(
                    "\n\n（バックグラウンドの作業が {minutes} 分たっても終わらなかったため、待つのをやめました。止まった作業: {}）",
                    self.cut_off_background.join("、")
                ));
            } else if !left_behind.is_empty() {
                text.push_str(&format!(
                    "\n\n（終わっていないバックグラウンドの作業は止めました: {}）",
                    labels(&left_behind).join("、")
                ));
            }
            return Report {
                status: TurnStatus::Done,
                text,
                error: None,
                denials,
                usage,
            };
        }
        let name = self.cli.name();
        let message = match (result, not_started) {
            (Some(result), _) => ["result", "subtype"]
                .iter()
                .find_map(|name| result[*name].as_str().filter(|text| !text.is_empty()))
                .map_or_else(|| format!("{name} がエラーで止まりました"), str::to_string),
            (None, Some(error)) => format!("{name} を起動できませんでした: {error}"),
            (None, None) => {
                let code = code.map_or("?".to_string(), |code| code.to_string());
                let mut message = format!("{name} が終了しました（終了コード {code}）");
                if !stderr.trim().is_empty() {
                    message.push('\n');
                    message.push_str(stderr.trim());
                }
                message
            }
        };
        // What was denied stays in the report of a failed turn too: it is decided on either way.
        Report {
            denials,
            usage,
            ..failed(message)
        }
    }
}

fn labels(background: &[(String, BackgroundWork)]) -> Vec<String> {
    background
        .iter()
        .map(|(_, work)| work.label.clone())
        .collect()
}

mod agy;
#[cfg(test)]
mod tests;
