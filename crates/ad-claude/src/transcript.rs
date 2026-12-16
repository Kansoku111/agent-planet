//! Reads the file Claude Code keeps of a conversation (its "transcript", one
//! JSON object per line) and folds it into the turns the thread view shows, so
//! a CL task can be read as a chat instead of a terminal screen (the old
//! server/claude-transcript.js). The file can be hundreds of MB (it holds every
//! request Claude Code sent), so it is read in pieces, lines that are not
//! messages are skipped unparsed, and later reads continue where the last one
//! stopped.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::usage::{Pricer, SavedScore, Score, ScoreBook, Scores, TurnUsage, response_usage};

/// Turns kept in memory and sent; the ones before them are only counted.
pub const MAX_TURNS: usize = 80;
const CHUNK: usize = 4 * 1024 * 1024;
/// A longer line is a request body or a pasted file, never a message to show.
const MAX_LINE: usize = 8 * 1024 * 1024;
const MAX_CACHED: usize = 6;
const IDLE: Duration = Duration::from_secs(10 * 60);
/// Longer tool output is cut in the middle (the old app's value).
const MAX_OUTPUT_CHARS: usize = 24_000;

/// Lines that hold messages start with one of these (the others are requests,
/// snapshots and bookkeeping).
const WANTED: [&[u8]; 2] = [br#"{"parentUuid""#, br#"{"type":"system""#];

macro_rules! pattern {
    ($name:ident, $source:expr) => {
        static $name: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($source).expect("a valid pattern"));
    };
}

pattern!(
    NOISE,
    r"^<(local-command-|task-notification|bash-(stdout|stderr)>|system-reminder>\s*$)"
);
pattern!(REMINDER, r"<system-reminder>(?s:.*?)</system-reminder>");
pattern!(SUMMARY, r"<summary>((?s:.*?))</summary>");
pattern!(EVENT, r"<event>((?s:.*?))</event>");
pattern!(COMMAND, r"<command-name>\s*([^<]*?)\s*</command-name>");
pattern!(ARGS, r"<command-args>((?s:.*?))</command-args>");
pattern!(SHELL, r"<bash-input>((?s:.*?))</bash-input>");
pattern!(
    LOGIN_EXPIRED,
    r"(?i)^Login expired\s*[·•-]\s*Please run /login[.!]?$"
);
// Calls that spend tokens in logs of their own; their absence here is not
// evidence of no use.
pattern!(
    UNTRACKED,
    r"^(Agent|Task|Workflow)$|(?:^|__)subagent(?:_|$)"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnStatus {
    Running,
    Done,
    Cancelled,
    /// Only runs without a terminal end like this (src/headless).
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    InProgress,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum Item {
    Agent {
        id: String,
        text: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        claude_login_required: bool,
    },
    Thought {
        id: String,
        text: String,
    },
    Tool {
        id: String,
        name: String,
        kind: &'static str,
        status: ToolStatus,
        input: Map<String, Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        started_at: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        ended_at: Option<i64>,
    },
    Notice {
        id: String,
        level: &'static str,
        text: String,
    },
    /// What the user typed while Claude Code worked.
    Steer {
        id: String,
        text: String,
        images: Vec<Value>,
        at: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Prompt {
    pub text: String,
    pub images: Vec<Value>,
    /// Claude Code started this turn itself, on news from its background
    /// work; `text` is that news.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub notification: bool,
}

/// Why a turn ended in an error.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TurnError {
    pub message: String,
}

/// A command that goes on behind a turn that has answered.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BackgroundWork {
    pub label: String,
    pub since: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    pub id: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub status: TurnStatus,
    pub stop_reason: Option<String>,
    pub error: Option<TurnError>,
    pub user: Prompt,
    pub items: Vec<Item>,
    /// While a turn run without a terminal has answered and waits for these.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub background: Vec<BackgroundWork>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<TurnUsage>,
    /// The task's score up to the end of this turn.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_score: Option<Score>,
    /// Only a turn run without a terminal measures it; once over, it keeps the settled one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_speed: Option<crate::speed::Speed>,
    /// Time breakdown (headless runs; the TUI transcript cannot separate its parts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<ad_core::TurnTiming>,
    #[serde(skip)]
    pub(crate) rev: u64,
}

/// What a viewer gets: everything on its first read, then the turns changed
/// since the read whose `epoch` and `rev` it sends back.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Snapshot {
    pub epoch: Option<String>,
    pub rev: u64,
    pub omitted: u64,
    pub reset: bool,
    pub turns: Vec<Turn>,
    pub ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<Score>,
}

impl Snapshot {
    /// There is no conversation file yet.
    pub fn none() -> Snapshot {
        Snapshot {
            epoch: None,
            rev: 0,
            omitted: 0,
            reset: true,
            turns: Vec::new(),
            ids: Vec::new(),
            score: None,
        }
    }
}

/// The text a user entry shows: slash and `!` shell commands as typed, system
/// reminders and command output left out.
pub fn user_text(content: &Value) -> String {
    let parts: Vec<&str> = match content {
        Value::String(text) => vec![text.as_str()],
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| match block["type"].as_str() {
                Some("text") => block["text"].as_str(),
                Some("image") => Some("[画像]"),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    };
    let mut shown = Vec::new();
    for part in parts {
        if let Some(command) = COMMAND.captures(part) {
            let args = ARGS
                .captures(part)
                .map(|args| args[1].trim().to_string())
                .filter(|args| !args.is_empty());
            shown.push(match args {
                Some(args) => format!("{} {args}", &command[1]),
                None => command[1].to_string(),
            });
        } else if let Some(shell) = SHELL.captures(part) {
            shown.push(format!("! {}", shell[1].trim()));
        } else {
            let text = REMINDER.replace_all(part, "");
            let text = text.trim();
            if !text.is_empty() && !NOISE.is_match(text) {
                shown.push(text.to_string());
            }
        }
    }
    shown.join("\n\n")
}

/// The news a background-task notification brings, when the user entry is
/// one: Claude Code takes a turn of its own on it, and a reply to it must not
/// pass as the answer to the turn before.
fn notification_text(entry: &Value) -> Option<String> {
    let text = match &entry["message"]["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let text = REMINDER.replace_all(&text, "");
    let text = text.trim();
    if !text.starts_with("<task-notification") && entry["origin"]["kind"] != "task-notification" {
        return None;
    }
    let mut lines: Vec<String> = SUMMARY
        .captures_iter(text)
        .chain(EVENT.captures_iter(text))
        .map(|found| found[1].trim().to_string())
        .filter(|part| !part.is_empty())
        .collect();
    if lines.is_empty() {
        lines.push("バックグラウンドの作業から知らせが届きました".to_string());
    }
    Some(shorten(&lines.join("\n")))
}

/// Whether a tool of this name spends tokens that its caller's replies do not report.
pub(crate) fn spends_elsewhere(name: &str) -> bool {
    UNTRACKED.is_match(name)
}

/// Keeps the head and tail of very long text.
fn shorten(text: &str) -> String {
    let count = text.chars().count();
    if count <= MAX_OUTPUT_CHARS {
        return text.to_string();
    }
    let half = MAX_OUTPUT_CHARS / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text.chars().skip(count - half).collect();
    format!(
        "{head}\n… ({} 文字省略) …\n{tail}",
        grouped(count - MAX_OUTPUT_CHARS)
    )
}

/// `12345` as `12,345`.
fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// A tool call's arguments, with a very long text (a file being written) cut.
fn short_input(input: &Value) -> Map<String, Value> {
    input
        .as_object()
        .map(|fields| {
            fields
                .iter()
                .map(|(key, value)| {
                    let value = match value {
                        Value::String(text) => shorten(text).into(),
                        other => other.clone(),
                    };
                    (key.clone(), value)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| match block["type"].as_str() {
                Some("text") => block["text"].as_str().map(str::to_string),
                Some("image") => Some("[画像]".to_string()),
                _ => None,
            })
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn time_of(entry: &Value) -> i64 {
    entry["timestamp"]
        .as_str()
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map_or_else(
            || chrono::Utc::now().timestamp_millis(),
            |time| time.timestamp_millis(),
        )
}

fn id_of(value: &Value) -> Option<String> {
    value.as_str().map(str::to_string)
}

fn new_epoch() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

struct Response {
    turn_id: String,
    usage: TurnUsage,
}

/// The conversation of one transcript file, kept up to date as the file grows.
pub struct Conversation {
    epoch: String,
    offset: u64,
    rest: Vec<u8>,
    skipping: bool,
    turns: VecDeque<Turn>,
    responses: HashMap<String, Response>,
    /// Finished turns without usage, counted as one unpriced response until
    /// their usage arrives.
    missing: HashSet<String>,
    untracked: HashSet<String>,
    total: Score,
    omitted: u64,
    rev: u64,
    scores: ScoreBook,
}

impl Conversation {
    pub fn new(scores: ScoreBook) -> Conversation {
        Conversation {
            epoch: new_epoch(),
            offset: 0,
            rest: Vec::new(),
            skipping: false,
            turns: VecDeque::new(),
            responses: HashMap::new(),
            missing: HashSet::new(),
            untracked: HashSet::new(),
            total: Score::default(),
            omitted: 0,
            rev: 0,
            scores,
        }
    }

    pub fn turns(&self) -> impl Iterator<Item = &Turn> {
        self.turns.iter()
    }

    pub fn last_status(&self) -> Option<TurnStatus> {
        self.turns.back().map(|turn| turn.status)
    }

    fn book(&self) -> std::sync::MutexGuard<'_, Scores> {
        self.scores.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn touch(&mut self, index: usize) {
        self.rev += 1;
        self.turns[index].rev = self.rev;
    }

    fn finish(&mut self, index: usize, status: TurnStatus, at: i64) {
        let turn = &mut self.turns[index];
        if turn.status != TurnStatus::Running {
            return;
        }
        turn.status = status;
        turn.ended_at = Some(at);
        if turn.usage.is_none() {
            let id = turn.id.clone();
            self.total = self.total.plus(Score::UNKNOWN);
            turn.total_score = Some(self.total);
            self.book().insert(
                format!("turn:{id}"),
                SavedScore {
                    score: Score::UNKNOWN,
                    ..SavedScore::default()
                },
            );
            self.missing.insert(id);
        }
        self.touch(index);
    }

    fn finish_last(&mut self, status: TurnStatus, at: i64) {
        if let Some(index) = self.turns.len().checked_sub(1) {
            self.finish(index, status, at);
        }
    }

    fn start_turn(&mut self, entry: &Value, text: String, notification: bool) {
        self.finish_last(TurnStatus::Done, time_of(entry));
        let id = id_of(&entry["uuid"]).unwrap_or_else(|| format!("turn-{}", self.rev + 1));
        self.turns.push_back(Turn {
            id,
            started_at: time_of(entry),
            ended_at: None,
            status: TurnStatus::Running,
            stop_reason: None,
            error: None,
            user: Prompt {
                text,
                images: Vec::new(),
                notification,
            },
            items: Vec::new(),
            usage: None,
            total_score: None,
            background: Vec::new(),
            output_speed: None,
            timing: None,
            rev: 0,
        });
        self.touch(self.turns.len() - 1);
        while self.turns.len() > MAX_TURNS {
            self.turns.pop_front();
            self.omitted += 1;
        }
    }

    /// Adds the usage of an assistant message. Claude Code writes one message
    /// as several lines with the same ID; the latest numbers replace the others.
    fn add_usage(&mut self, entry: &Value, pricer: &dyn Pricer) {
        let message = &entry["message"];
        let Some(id) = id_of(&message["id"]).or_else(|| id_of(&entry["uuid"])) else {
            return;
        };
        let saved = self.book().get(&id).cloned();
        let Some((usage, scored)) = response_usage(message, pricer, saved.as_ref()) else {
            return;
        };
        let previous = self.responses.get(&id);
        if let Some(previous) = previous
            && saved
                .as_ref()
                .is_some_and(|s| s.signature == scored.signature)
            && previous.usage.score == usage.score
        {
            return;
        }
        let Some(current) = self.turns.back().map(|turn| turn.id.clone()) else {
            return;
        };
        let turn_id = previous.map_or(current, |previous| previous.turn_id.clone());
        let old = previous.map(|previous| previous.usage.clone());
        let mut delta = match &old {
            Some(old) => usage.score.minus(old.score),
            None => usage.score,
        };
        if old.is_none() && self.missing.remove(&turn_id) {
            delta.unpriced -= 1;
        }
        self.book().remove(&format!("turn:{turn_id}"));
        let index = self.turns.iter().position(|turn| turn.id == turn_id);
        if let Some(index) = index {
            let turn = &mut self.turns[index];
            let total = turn.usage.get_or_insert_with(TurnUsage::default);
            total.add(&usage);
            if let Some(old) = &old {
                total.remove(old);
            }
        }
        self.total = self.total.plus(delta);
        let last = self.turns.len() - 1;
        for later in index.unwrap_or(0)..=last {
            let turn = &mut self.turns[later];
            turn.total_score = Some(if later == last {
                self.total
            } else {
                turn.total_score.unwrap_or_default().plus(delta)
            });
            self.touch(later);
        }
        self.responses
            .insert(id.clone(), Response { turn_id, usage });
        self.book().insert(id, scored);
    }

    fn count_untracked(&mut self, blocks: &[Value]) {
        for block in blocks {
            if block["type"] != "tool_use" || !block["name"].as_str().is_some_and(spends_elsewhere)
            {
                continue;
            }
            let Some(id) = id_of(&block["id"]).filter(|id| !id.is_empty()) else {
                continue;
            };
            if !self.untracked.insert(id.clone()) {
                continue;
            }
            self.book().insert(
                format!("external:{id}"),
                SavedScore {
                    score: Score::UNKNOWN,
                    ..SavedScore::default()
                },
            );
            self.total = self.total.plus(Score::UNKNOWN);
            if let Some(turn) = self.turns.back_mut() {
                turn.total_score = Some(self.total);
            }
        }
    }

    /// Folds one parsed line in.
    pub fn add(&mut self, entry: &Value, pricer: &dyn Pricer) {
        if !entry.is_object() || entry["isSidechain"] == true {
            return;
        }
        match entry["type"].as_str() {
            Some("system") => self.add_system(entry),
            // What the user typed while Claude Code worked: it read it at its
            // next step. The other queued commands are notifications.
            Some("attachment") => {
                let queued = &entry["attachment"];
                if queued["type"] != "queued_command"
                    || queued["commandMode"] != "prompt"
                    || queued["origin"]["kind"] != "human"
                {
                    return;
                }
                let text = user_text(&queued["prompt"]);
                if let Some(index) = self.turns.len().checked_sub(1)
                    && !text.is_empty()
                {
                    self.turns[index].items.push(Item::Steer {
                        id: id_of(&entry["uuid"]).unwrap_or_default(),
                        text,
                        images: Vec::new(),
                        at: time_of(entry),
                    });
                    self.touch(index);
                }
            }
            Some("user") => self.add_user(entry),
            Some("assistant") => self.add_assistant(entry, pricer),
            _ => {}
        }
    }

    fn add_system(&mut self, entry: &Value) {
        let Some(index) = self.turns.len().checked_sub(1) else {
            return;
        };
        match entry["subtype"].as_str() {
            Some("turn_duration") => self.finish(index, TurnStatus::Done, time_of(entry)),
            Some("compact_boundary") => {
                self.turns[index].items.push(Item::Notice {
                    id: id_of(&entry["uuid"]).unwrap_or_default(),
                    level: "info",
                    text: "会話を要約して続けています".to_string(),
                });
                self.touch(index);
            }
            _ => {}
        }
    }

    fn add_user(&mut self, entry: &Value) {
        if entry["isMeta"] == true || entry["isCompactSummary"] == true {
            return;
        }
        let content = &entry["message"]["content"];
        let results: Vec<&Value> = content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "tool_result")
            .collect();
        for result in &results {
            self.add_result(entry, result);
        }
        if !results.is_empty() {
            return;
        }
        if let Some(news) = notification_text(entry) {
            self.start_turn(entry, news, true);
            return;
        }
        let text = user_text(content);
        if text.is_empty() {
        } else if text.starts_with("[Request interrupted by user") {
            self.finish_last(TurnStatus::Cancelled, time_of(entry));
        } else {
            self.start_turn(entry, text, false);
        }
    }

    fn add_result(&mut self, entry: &Value, result: &Value) {
        let Some(call) = result["tool_use_id"].as_str() else {
            return;
        };
        // The latest turn first: that is where the open calls are.
        for index in (0..self.turns.len()).rev() {
            for item in &mut self.turns[index].items {
                if let Item::Tool {
                    id,
                    output,
                    status,
                    ended_at,
                    ..
                } = item
                    && id == call
                {
                    *output = Some(shorten(&result_text(&result["content"])));
                    *status = if result["is_error"] == true {
                        ToolStatus::Failed
                    } else {
                        ToolStatus::Completed
                    };
                    *ended_at = Some(time_of(entry));
                    self.touch(index);
                    return;
                }
            }
        }
    }

    fn add_assistant(&mut self, entry: &Value, pricer: &dyn Pricer) {
        let Some(content) = entry["message"]["content"].as_array() else {
            return;
        };
        if self.turns.is_empty() {
            self.start_turn(entry, String::new(), false);
        }
        self.add_usage(entry, pricer);
        self.count_untracked(content);
        let uuid = id_of(&entry["uuid"]).unwrap_or_default();
        let index = self.turns.len() - 1;
        for (block_index, block) in content.iter().enumerate() {
            let id = format!("{uuid}:{block_index}");
            let non_blank = |key: &str| {
                block[key]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                    .map(str::to_string)
            };
            let item = match block["type"].as_str() {
                Some("text") => non_blank("text").map(|text| {
                    // Only Claude Code's own authentication error is a login
                    // prompt, not a model quoting it.
                    let claude_login_required = entry["isApiErrorMessage"] == true
                        && entry["error"] == "authentication_failed"
                        && LOGIN_EXPIRED.is_match(text.trim());
                    Item::Agent {
                        id,
                        text,
                        claude_login_required,
                    }
                }),
                Some("thinking") => non_blank("thinking").map(|text| Item::Thought { id, text }),
                Some("tool_use") => {
                    id_of(&block["id"])
                        .filter(|call| !call.is_empty())
                        .map(|call| Item::Tool {
                            id: call,
                            name: block["name"].as_str().unwrap_or("tool").to_string(),
                            kind: "other",
                            status: ToolStatus::InProgress,
                            input: short_input(&block["input"]),
                            output: None,
                            started_at: time_of(entry),
                            ended_at: None,
                        })
                }
                _ => None,
            };
            self.turns[index].items.extend(item);
        }
        self.touch(index);
    }

    /// Takes more of the file's bytes, following the ones taken before.
    pub fn feed(&mut self, chunk: &[u8], pricer: &dyn Pricer) {
        self.offset += chunk.len() as u64;
        let mut data = chunk;
        while let Some(end) = data.iter().position(|byte| *byte == b'\n') {
            let (line, after) = data.split_at(end);
            if self.skipping {
                self.skipping = false;
            } else if self.rest.is_empty() {
                self.line(line, pricer);
            } else {
                let mut whole = std::mem::take(&mut self.rest);
                whole.extend_from_slice(line);
                self.line(&whole, pricer);
            }
            data = &after[1..];
        }
        if !self.skipping {
            self.rest.extend_from_slice(data);
            // A line that is already too long is dropped as it arrives.
            if self.rest.len() > MAX_LINE {
                self.skipping = true;
                self.rest = Vec::new();
            }
        }
    }

    fn line(&mut self, line: &[u8], pricer: &dyn Pricer) {
        let wanted = WANTED
            .iter()
            .any(|prefix| line.len() > prefix.len() && line.starts_with(prefix));
        // A half-written or odd line is skipped.
        if wanted && let Ok(entry) = serde_json::from_slice::<Value>(line) {
            self.add(&entry, pricer);
        }
    }

    /// Reads what the file gained since the last time.
    fn catch_up(&mut self, file: &Path, pricer: &dyn Pricer) -> io::Result<()> {
        let mut handle = File::open(file)?;
        let size = handle.metadata()?.len();
        if size < self.offset {
            // Rewritten: read it anew. The scores stay.
            let scores = self.scores.clone();
            *self = Conversation::new(scores);
        }
        if self.offset >= size {
            return Ok(());
        }
        handle.seek(SeekFrom::Start(self.offset))?;
        let mut buffer = vec![0u8; CHUNK.min((size - self.offset) as usize)];
        while self.offset < size {
            let left = (size - self.offset).min(buffer.len() as u64) as usize;
            let count = handle.read(&mut buffer[..left])?;
            if count == 0 {
                break;
            }
            self.feed(&buffer[..count], pricer);
        }
        Ok(())
    }

    /// What changed after the read a viewer knows (`epoch`, `since`); all of it
    /// when it does not know this conversation.
    pub fn snapshot(&self, epoch: Option<&str>, since: u64) -> Snapshot {
        let known = epoch == Some(self.epoch.as_str()) && since <= self.rev;
        let since = if known { since } else { 0 };
        Snapshot {
            epoch: Some(self.epoch.clone()),
            rev: self.rev,
            omitted: self.omitted,
            reset: since == 0,
            turns: self
                .turns
                .iter()
                .filter(|turn| turn.rev > since)
                .cloned()
                .collect(),
            ids: self.turns.iter().map(|turn| turn.id.clone()).collect(),
            score: Some(self.total),
        }
    }
}

struct Cached {
    conversation: Arc<Mutex<Conversation>>,
    used: Instant,
}

/// The conversations of the transcript files in use, each read once and then
/// followed.
#[derive(Default)]
pub struct Transcripts {
    files: Mutex<HashMap<PathBuf, Cached>>,
}

impl Transcripts {
    fn entry(&self, file: &Path, scores: &ScoreBook) -> Arc<Mutex<Conversation>> {
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        files.retain(|_, cached| now.duration_since(cached.used) <= IDLE);
        let cached = files.entry(file.to_path_buf()).or_insert_with(|| Cached {
            conversation: Arc::new(Mutex::new(Conversation::new(scores.clone()))),
            used: now,
        });
        cached.used = now;
        let conversation = cached.conversation.clone();
        while files.len() > MAX_CACHED {
            let oldest = files
                .iter()
                .min_by_key(|(_, cached)| cached.used)
                .map(|(file, _)| file.clone());
            match oldest {
                Some(oldest) => files.remove(&oldest),
                None => break,
            };
        }
        conversation
    }

    /// The conversation in `file` (blocking; one read of a file at a time).
    pub fn read(
        &self,
        file: &Path,
        epoch: Option<&str>,
        since: u64,
        scores: &ScoreBook,
        pricer: &dyn Pricer,
    ) -> io::Result<Snapshot> {
        let entry = self.entry(file, scores);
        let mut conversation = entry.lock().unwrap_or_else(|e| e.into_inner());
        conversation.catch_up(file, pricer)?;
        Ok(conversation.snapshot(epoch, since))
    }

    /// The text of the last prompt and whether its turn ended.
    pub fn last_turn(
        &self,
        file: &Path,
        scores: &ScoreBook,
        pricer: &dyn Pricer,
    ) -> io::Result<Option<TurnStatus>> {
        let entry = self.entry(file, scores);
        let mut conversation = entry.lock().unwrap_or_else(|e| e.into_inner());
        conversation.catch_up(file, pricer)?;
        Ok(conversation.last_status())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::usage::tests::{Fixed, rates};
    use crate::usage::{NoPrices, total};

    fn stamp(second: u32) -> String {
        format!("2026-10-20T00:{:02}:{:02}.000Z", second / 60, second % 60)
    }

    fn millis(second: u32) -> i64 {
        chrono::DateTime::parse_from_rfc3339(&stamp(second))
            .unwrap()
            .timestamp_millis()
    }

    fn user(uuid: &str, content: Value, second: u32) -> Value {
        json!({ "parentUuid": null, "isSidechain": false, "type": "user", "uuid": uuid,
            "timestamp": stamp(second), "message": { "role": "user", "content": content } })
    }

    fn assistant(uuid: &str, content: Value, second: u32) -> Value {
        json!({ "parentUuid": null, "isSidechain": false, "type": "assistant", "uuid": uuid,
            "timestamp": stamp(second), "message": { "role": "assistant", "content": content } })
    }

    fn with(mut entry: Value, extra: Value) -> Value {
        entry
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        entry
    }

    /// A line as Claude Code writes it: `parentUuid` first, or `type` for a
    /// system line.
    fn line(entry: &Value) -> String {
        let fields = entry.as_object().unwrap();
        let first = if fields.contains_key("parentUuid") {
            "parentUuid"
        } else {
            "type"
        };
        let mut out = format!("{{{}:{}", json!(first), fields[first]);
        for (key, value) in fields.iter().filter(|(key, _)| *key != first) {
            out.push_str(&format!(",{}:{value}", json!(key)));
        }
        out.push_str("}\n");
        out
    }

    fn conversation(entries: &[Value]) -> Conversation {
        let mut conversation = Conversation::new(ScoreBook::default());
        for entry in entries {
            conversation.add(entry, &NoPrices);
        }
        conversation
    }

    fn turns(conversation: &Conversation) -> Vec<Value> {
        conversation
            .turns()
            .map(|turn| serde_json::to_value(turn).unwrap())
            .collect()
    }

    #[test]
    fn a_prompt_a_tool_call_and_the_answer_make_one_turn() {
        let built = conversation(&[
            user("u1", json!("ファイルを読んで"), 1),
            assistant(
                "a1",
                json!([{ "type": "text", "text": "読みます。" },
                { "type": "tool_use", "id": "t1", "name": "Read", "input": { "file_path": "a.md" } }]),
                2,
            ),
            user(
                "u2",
                json!([{ "type": "tool_result", "tool_use_id": "t1", "content": "中身", "is_error": false }]),
                3,
            ),
            assistant("a2", json!([{ "type": "text", "text": "読みました。" }]), 4),
            json!({ "type": "system", "subtype": "turn_duration", "timestamp": stamp(5), "uuid": "s1" }),
        ]);
        let turns = turns(&built);
        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0]["user"],
            json!({ "text": "ファイルを読んで", "images": [] })
        );
        assert_eq!(turns[0]["status"], "done");
        assert_eq!(turns[0]["endedAt"], millis(5));
        assert_eq!(
            turns[0]["items"],
            json!([
                { "type": "agent", "id": "a1:0", "text": "読みます。" },
                { "type": "tool", "id": "t1", "name": "Read", "kind": "other", "status": "completed",
                    "input": { "file_path": "a.md" }, "output": "中身", "startedAt": millis(2), "endedAt": millis(3) },
                { "type": "agent", "id": "a2:0", "text": "読みました。" },
            ])
        );
    }

    #[test]
    fn only_claude_codes_login_error_offers_the_login() {
        let flags = json!({ "isApiErrorMessage": true, "error": "authentication_failed" });
        let item = |text: &str, extra: Value| {
            let built = conversation(&[
                user("u", json!("hello"), 1),
                with(
                    assistant("a", json!([{ "type": "text", "text": text }]), 2),
                    extra,
                ),
            ]);
            turns(&built)[0]["items"][0].clone()
        };
        for text in [
            "Login expired · Please run /login",
            "Login expired - Please run /login.",
        ] {
            assert_eq!(item(text, flags.clone())["claudeLoginRequired"], true);
        }
        for (text, extra) in [
            ("Login expired · Please run /login", json!({})),
            (
                "Login expired · Please run /login",
                json!({ "error": "authentication_failed" }),
            ),
            (
                "Login expired · Please run /login",
                json!({ "isApiErrorMessage": true, "error": "rate_limit" }),
            ),
            ("Not logged in · Please run /login", flags.clone()),
            (
                "The error says: Login expired · Please run /login",
                flags.clone(),
            ),
        ] {
            assert!(
                item(text, extra).get("claudeLoginRequired").is_none(),
                "{text}"
            );
        }
    }

    #[test]
    fn turns_end_with_the_next_prompt_or_an_interrupt() {
        let mut built = conversation(&[
            user("u1", json!("やって"), 1),
            assistant(
                "a1",
                json!([{ "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "x" } }]),
                2,
            ),
        ]);
        assert_eq!(built.last_status(), Some(TurnStatus::Running));
        assert_eq!(turns(&built)[0]["items"][0]["status"], "in_progress");
        built.add(
            &user(
                "u2",
                json!([{ "type": "tool_result", "tool_use_id": "t1",
                "content": [{ "type": "text", "text": "エラー" }], "is_error": true }]),
                3,
            ),
            &NoPrices,
        );
        assert_eq!(turns(&built)[0]["items"][0]["status"], "failed");
        assert_eq!(turns(&built)[0]["items"][0]["output"], "エラー");
        built.add(&user("u3", json!("二つ目"), 4), &NoPrices);
        built.add(
            &user(
                "u4",
                json!([{ "type": "text", "text": "[Request interrupted by user]" }]),
                5,
            ),
            &NoPrices,
        );
        let statuses: Vec<Value> = turns(&built).iter().map(|t| t["status"].clone()).collect();
        assert_eq!(statuses, ["done", "cancelled"]);
    }

    #[test]
    fn meta_lines_subagents_summaries_and_command_output_are_hidden() {
        let built = conversation(&[
            with(
                user(
                    "m1",
                    json!("<local-command-caveat>ignore</local-command-caveat>"),
                    1,
                ),
                json!({ "isMeta": true }),
            ),
            user(
                "c1",
                json!("<local-command-stdout>ok</local-command-stdout>"),
                2,
            ),
            with(
                user("s1", json!("要約"), 3),
                json!({ "isCompactSummary": true }),
            ),
            user("u1", json!("<system-reminder>隠す</system-reminder>"), 4),
            user("u2", json!("見せる"), 5),
            with(
                assistant("a1", json!([{ "type": "text", "text": "サブ" }]), 6),
                json!({ "isSidechain": true }),
            ),
            assistant(
                "a2",
                json!([{ "type": "thinking", "thinking": "", "signature": "x" }]),
                7,
            ),
        ]);
        let turns = turns(&built);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0]["user"]["text"], "見せる");
        assert_eq!(turns[0]["items"], json!([]));
    }

    #[test]
    fn what_the_user_typed_while_claude_worked_shows_in_the_turn() {
        let queued = |uuid: &str, prompt: Value, second: u32, extra: Value| {
            let attachment = with(
                json!({ "type": "queued_command", "prompt": prompt, "commandMode": "prompt", "origin": { "kind": "human" } }),
                extra,
            );
            json!({ "parentUuid": null, "isSidechain": false, "type": "attachment", "uuid": uuid,
                "timestamp": stamp(second), "attachment": attachment })
        };
        let mut built = conversation(&[
            queued("q0", json!("始まる前の入力"), 0, json!({})),
            user("u1", json!("調べて"), 1),
            assistant(
                "a1",
                json!([{ "type": "tool_use", "id": "t1", "name": "Read", "input": {} }]),
                2,
            ),
            queued("q1", json!("その後デプロイして"), 3, json!({})),
            queued(
                "q2",
                json!("<task-notification>done</task-notification>"),
                4,
                json!({ "origin": { "kind": "task-notification" } }),
            ),
            queued("q3", json!("ls"), 5, json!({ "commandMode": "bash" })),
            queued(
                "q4",
                json!([{ "type": "text", "text": "<system-reminder>x</system-reminder>" }]),
                6,
                json!({}),
            ),
            assistant("a2", json!([{ "type": "text", "text": "済み" }]), 8),
        ]);
        let items = turns(&built)[0]["items"].clone();
        let kinds: Vec<&str> = items
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["tool", "steer", "agent"]);
        assert_eq!(
            items[1],
            json!({ "type": "steer", "id": "q1", "text": "その後デプロイして", "images": [], "at": millis(3) })
        );
        let before = built.rev;
        built.add(&queued("q5", json!("もう一つ"), 9, json!({})), &NoPrices);
        assert_eq!(built.rev, before + 1);
    }

    #[test]
    fn a_notification_after_the_answer_starts_a_turn_of_its_own() {
        let news = "<task-notification>\n<task-id>b1</task-id>\n<summary>Monitor event: \"L14\"</summary>\n<event>== grade L14 start</event>\n</task-notification>";
        let built = conversation(&[
            user("u1", json!("補正してる？"), 1),
            assistant("a1", json!([{ "type": "text", "text": "いいえ。" }]), 2),
            json!({ "type": "system", "subtype": "turn_duration", "timestamp": stamp(3), "uuid": "s1" }),
            with(
                user("u2", json!(news), 4),
                json!({ "origin": { "kind": "task-notification" } }),
            ),
            assistant(
                "a2",
                json!([{ "type": "tool_use", "id": "t1", "name": "Bash", "input": {} }]),
                5,
            ),
            user(
                "u3",
                json!([{ "type": "tool_result", "tool_use_id": "t1", "content": "log" }]),
                6,
            ),
            assistant(
                "a3",
                json!([{ "type": "text", "text": "No response requested." }]),
                7,
            ),
        ]);
        let turns = turns(&built);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0]["items"][0]["text"], "いいえ。");
        assert_eq!(turns[0]["items"].as_array().unwrap().len(), 1);
        assert_eq!(turns[0]["user"].get("notification"), None);
        assert_eq!(
            turns[1]["user"],
            json!({ "text": "Monitor event: \"L14\"\n== grade L14 start", "images": [], "notification": true })
        );
        assert_eq!(turns[1]["items"][1]["text"], "No response requested.");
    }

    #[test]
    fn commands_show_as_typed() {
        assert_eq!(
            user_text(&json!(
                "<command-name>/model</command-name>\n <command-message>model</command-message>\n <command-args>opus</command-args>"
            )),
            "/model opus"
        );
        assert_eq!(
            user_text(
                &json!([{ "type": "text", "text": "<system-reminder>x</system-reminder>\n質問です" }, { "type": "image", "source": {} }])
            ),
            "質問です\n\n[画像]"
        );
        assert_eq!(
            user_text(&json!("<bash-input>ls -la</bash-input>")),
            "! ls -la"
        );
        let built = conversation(&[
            user("u1", json!("<bash-input>git status</bash-input>"), 1),
            user(
                "u2",
                json!("<bash-stdout>On branch main</bash-stdout><bash-stderr></bash-stderr>"),
                2,
            ),
        ]);
        assert_eq!(turns(&built).len(), 1);
    }

    #[test]
    fn long_output_is_cut_in_the_middle_and_old_turns_are_counted() {
        let long = "x".repeat(MAX_OUTPUT_CHARS + 1234);
        let cut = shorten(&long);
        assert!(cut.contains("\n… (1,234 文字省略) …\n"));
        assert_eq!(grouped(1234567), "1,234,567");
        assert_eq!(grouped(12), "12");
        let entries: Vec<Value> = (0..MAX_TURNS + 5)
            .map(|i| user(&format!("u{i}"), json!(format!("質問{i}")), i as u32))
            .collect();
        let built = conversation(&entries);
        let snapshot = built.snapshot(None, 0);
        assert_eq!((snapshot.turns.len(), snapshot.omitted), (MAX_TURNS, 5));
        assert_eq!(snapshot.turns[0].user.text, "質問5");
    }

    #[test]
    fn usage_is_counted_once_per_response_and_follows_replacements() {
        let scores = ScoreBook::default();
        let pricer = Fixed(rates());
        let mut built = Conversation::new(scores.clone());
        let reply = |output: u64, second: u32| {
            let mut entry = assistant("a1", json!([{ "type": "text", "text": "x" }]), second);
            entry["message"]["id"] = "msg_1".into();
            entry["message"]["model"] = "claude-x".into();
            entry["message"]["usage"] = json!({ "input_tokens": 100, "output_tokens": output });
            entry
        };
        built.add(&user("u1", json!("q"), 1), &pricer);
        built.add(&reply(10, 2), &pricer);
        built.add(&reply(30, 3), &pricer);
        built.add(&reply(30, 3), &pricer);
        let turn = &turns(&built)[0];
        assert_eq!(turn["usage"]["requests"], 1);
        assert_eq!(turn["usage"]["output"], 30);
        let points = (100.0 * 10.0 + 30.0 * 50.0) / 1e6 / crate::usage::USD_PER_POINT;
        let sum = total(&scores.lock().unwrap());
        assert!((sum.points - points).abs() < 1e-9, "{sum:?}");
        assert_eq!((sum.priced, sum.unpriced), (1, 0));
        assert_eq!(turn["totalScore"]["priced"], 1);

        // A turn that ends without usage counts as one unpriced response until
        // its usage arrives. A subagent call counts too.
        built.add(&user("u2", json!("q2"), 4), &pricer);
        built.add(&user("u3", json!("q3"), 5), &pricer);
        assert_eq!(total(&scores.lock().unwrap()).unpriced, 1);
        built.add(
            &assistant("a3", json!([{ "type": "tool_use", "id": "t9", "name": "mcp__x__subagent_gpt", "input": {} }]), 6),
            &pricer,
        );
        assert_eq!(total(&scores.lock().unwrap()).unpriced, 2);
        assert_eq!(built.snapshot(None, 0).score.unwrap().unpriced, 2);
    }

    #[test]
    fn a_read_gives_everything_first_and_then_only_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("session.jsonl");
        let noise = format!(
            "{}\n",
            json!({ "type": "api-request-blob", "message": { "content": "x".repeat(2000) } })
        );
        let first_lines = [
            user("u1", json!("一つ目"), 1),
            assistant("a1", json!([{ "type": "text", "text": "答え" }]), 2),
        ];
        let mut content = noise + &first_lines.iter().map(line).collect::<String>();
        std::fs::write(&file, &content).unwrap();
        let transcripts = Transcripts::default();
        let scores = ScoreBook::default();
        let read = |epoch: Option<&str>, since| {
            transcripts
                .read(&file, epoch, since, &scores, &NoPrices)
                .unwrap()
        };
        let first = read(None, 0);
        assert!(first.reset);
        assert_eq!(first.ids, ["u1"]);
        let epoch = first.epoch.clone();
        let quiet = read(epoch.as_deref(), first.rev);
        assert!(!quiet.reset && quiet.turns.is_empty());

        // A half-written line waits for its end.
        let more = line(&user("u2", json!("二つ目"), 3));
        let (head, tail) = more.split_at(40);
        content.push_str(head);
        std::fs::write(&file, &content).unwrap();
        assert!(read(epoch.as_deref(), first.rev).turns.is_empty());
        content.push_str(tail);
        std::fs::write(&file, &content).unwrap();
        let next = read(epoch.as_deref(), first.rev);
        assert!(!next.reset);
        let ids: Vec<&str> = next.turns.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["u1", "u2"]);
        assert_eq!(next.turns[0].status, TurnStatus::Done);
        let other = read(Some("old"), next.rev);
        assert!(other.reset);
        assert_eq!(other.turns.len(), 2);
        // A file written anew is read from its start.
        std::fs::write(&file, line(&user("n1", json!("別"), 9))).unwrap();
        let anew = read(epoch.as_deref(), next.rev);
        assert!(anew.reset);
        assert_eq!(anew.ids, ["n1"]);
    }

    #[test]
    fn a_very_long_line_is_dropped_as_it_arrives() {
        let mut built = Conversation::new(ScoreBook::default());
        let long = line(&user("big", json!("y".repeat(MAX_LINE)), 1));
        let (a, b) = long.as_bytes().split_at(MAX_LINE + 10);
        built.feed(a, &NoPrices);
        assert!(built.rest.is_empty());
        built.feed(b, &NoPrices);
        built.feed(line(&user("small", json!("ok"), 2)).as_bytes(), &NoPrices);
        let ids: Vec<&str> = built.turns().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["small"]);
    }
}
