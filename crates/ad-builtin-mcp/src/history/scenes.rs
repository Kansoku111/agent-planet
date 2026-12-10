//! The turns of every kind of task, as the improvement of a skill or of AGENTS.md reads them
//! (docs/spec/features.md 2.4「スキルと AGENTS.md の改善」). Like the search it never returns
//! tool inputs, tool outputs or thoughts: of a tool call only its name when it failed, and
//! the name of a skill it loaded. No model is asked; the browser asks for it.
//!
//! Files written more than the window ago are not opened (a turn is saved after it starts),
//! and a file read once is kept until it changes: Claude Code's transcripts alone can be
//! hundreds of megabytes.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::claude;
use super::store::{HistoryStore, Kind, read_json, truthy};

/// The kinds of task, as the project row starts them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TaskKind {
    /// Rpi, this app's own agent.
    Rpi,
    /// Claude Code: a CL task, or a team's Claude child.
    Cl,
    /// Codex.
    Gp,
    /// Antigravity.
    Ag,
}

impl TaskKind {
    pub fn label(self) -> &'static str {
        match self {
            TaskKind::Rpi => "通常",
            TaskKind::Cl => "CL",
            TaskKind::Gp => "GP",
            TaskKind::Ag => "AG",
        }
    }
}

/// How a turn ended. Error messages are left out: they can quote what a tool or a service
/// returned.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ending {
    #[default]
    Unknown,
    Done,
    MaxTokens,
    Cancelled,
    Error,
    Running,
}

impl Ending {
    pub fn label(self) -> &'static str {
        match self {
            Ending::Unknown => "不明",
            Ending::Done => "完了",
            Ending::MaxTokens => "出力の上限で停止",
            Ending::Cancelled => "中断",
            Ending::Error => "エラー",
            Ending::Running => "実行中",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnRecord {
    /// Milliseconds since the Unix epoch.
    pub at: Option<i64>,
    pub request: String,
    /// What the user sent while the turn ran.
    pub steers: Vec<String>,
    /// The last thing the agent said.
    pub reply: String,
    pub failed_tools: Vec<String>,
    pub ending: Ending,
    /// Skills loaded by a skill tool (`skill`, Claude Code's `Skill`), or by Claude Code for
    /// a `/name` the user typed.
    pub loaded: Vec<String>,
    /// The folder names before a `SKILL.md` that a reading tool call opened (GP and AG only):
    /// Codex and Antigravity load a skill by reading its file.
    pub read: Vec<String>,
    pub reverted: bool,
}

#[derive(Clone, Debug)]
pub struct SessionTurns {
    /// `thread:<id>`, `terminal:<id>`, `team:<id>`, `codex:<id>` or `agy:<id>`.
    pub id: String,
    pub kind: TaskKind,
    pub title: String,
    pub workspace: String,
    pub turns: Arc<Vec<TurnRecord>>,
}

/// What a file held when it was read.
#[derive(Clone, Debug)]
struct Parsed {
    title: String,
    workspace: Option<String>,
    /// A side chat's task, a worker of the removed AB, or a file whose id is not its name.
    hidden: bool,
    turns: Arc<Vec<TurnRecord>>,
}

/// The files read before, by path, while their size and time stay the same.
#[derive(Debug, Default)]
pub struct TurnCache {
    files: Mutex<HashMap<PathBuf, (u64, SystemTime, Parsed)>>,
}

impl TurnCache {
    fn get(&self, file: &Path, read: impl FnOnce() -> anyhow::Result<Parsed>) -> Option<Parsed> {
        let meta = std::fs::metadata(file).ok()?;
        let modified = meta.modified().ok()?;
        let key = (meta.len(), modified);
        if let Some((len, time, parsed)) = self
            .files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(file)
            && (*len, *time) == key
        {
            return Some(parsed.clone());
        }
        let parsed = match read() {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::debug!("history file {} skipped: {error:#}", file.display());
                return None;
            }
        };
        self.files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(file.to_path_buf(), (key.0, key.1, parsed.clone()));
        Some(parsed)
    }

    /// Drops the files a listing did not look at: removed tasks and ones older than its
    /// window, whose turns would otherwise stay in memory until the app closes.
    fn keep_only(&self, looked_at: &HashSet<PathBuf>) {
        self.files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|file, _| looked_at.contains(file));
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.files
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

fn written_since(file: &Path, since: i64) -> bool {
    let Ok(since) = u64::try_from(since) else {
        return true;
    };
    std::fs::metadata(file)
        .and_then(|meta| meta.modified())
        .is_ok_and(|time| time >= UNIX_EPOCH + Duration::from_millis(since))
}

/// A number, or a number written as text.
fn millis(value: &Value) -> Option<i64> {
    value
        .as_f64()
        .map(|ms| ms as i64)
        .or_else(|| value.as_str()?.parse().ok())
}

/// A tool's input, saved as an object or as its JSON text.
fn input_of(item: &Value) -> Value {
    match &item["input"] {
        Value::String(text) => serde_json::from_str(text).unwrap_or(Value::String(text.clone())),
        other => other.clone(),
    }
}

/// The folder names before each `SKILL.md` in the input's strings.
pub(crate) fn skill_files(input: &Value) -> Vec<String> {
    fn strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
        match value {
            Value::String(text) => out.push(text),
            Value::Array(values) => values.iter().for_each(|value| strings(value, out)),
            Value::Object(map) => map.values().for_each(|value| strings(value, out)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    let mut texts = Vec::new();
    strings(input, &mut texts);
    for text in texts {
        let text = text.replace('\\', "/");
        let lower = text.to_ascii_lowercase();
        let mut from = 0;
        while let Some(at) = lower[from..].find("/skill.md") {
            let end = from + at;
            let start = text[..end]
                .rfind(['/', '"', '\'', ' ', '`'])
                .map_or(0, |at| at + 1);
            let name = &text[start..end];
            if !name.is_empty() && !found.iter().any(|seen| seen == name) {
                found.push(name.to_string());
            }
            from = end + "/skill.md".len();
        }
    }
    found
}

fn push_once(list: &mut Vec<String>, name: &str) {
    if !name.is_empty() && !list.iter().any(|seen| seen == name) {
        list.push(name.to_string());
    }
}

/// The turns as this app saves them (`Turn` of docs/spec/data-formats.md 3.2).
pub(crate) fn saved_turns(turns: &Value, kind: TaskKind) -> Vec<TurnRecord> {
    let text = |value: &Value| value.as_str().unwrap_or_default().trim().to_string();
    let mut records = Vec::new();
    for turn in turns.as_array().into_iter().flatten() {
        let mut record = TurnRecord {
            at: millis(&turn["startedAt"]),
            request: text(&turn["user"]["text"]),
            reverted: truthy(&turn["revertedBy"]),
            ..TurnRecord::default()
        };
        for item in turn["items"].as_array().into_iter().flatten() {
            match item["type"].as_str() {
                Some("steer") => {
                    let steer = text(&item["text"]);
                    if !steer.is_empty() {
                        record.steers.push(steer);
                    }
                }
                Some("agent") => {
                    let said = text(&item["text"]);
                    if !said.is_empty() {
                        record.reply = said;
                    }
                }
                Some("tool") => {
                    let name = item["name"].as_str().unwrap_or_default();
                    if item["status"] == "failed" {
                        record.failed_tools.push(name.to_string());
                    }
                    let input = input_of(item);
                    match name {
                        "skill" => {
                            push_once(&mut record.loaded, input["name"].as_str().unwrap_or(""))
                        }
                        "Skill" => {
                            push_once(&mut record.loaded, input["skill"].as_str().unwrap_or(""))
                        }
                        _ => {}
                    }
                    let reads = matches!(item["kind"].as_str(), Some("read" | "execute"));
                    if reads && matches!(kind, TaskKind::Gp | TaskKind::Ag) {
                        for found in skill_files(&input) {
                            push_once(&mut record.read, &found);
                        }
                    }
                }
                _ => {}
            }
        }
        record.ending = match (turn["status"].as_str(), turn["stopReason"].as_str()) {
            (_, Some("cancelled" | "stopped")) | (Some("cancelled" | "stopped"), _) => {
                Ending::Cancelled
            }
            (Some("error"), _) => Ending::Error,
            (Some("running"), _) => Ending::Running,
            (Some("done"), Some("max_tokens")) => Ending::MaxTokens,
            (Some("done"), _) => Ending::Done,
            _ => Ending::Unknown,
        };
        records.push(record);
    }
    records
}

impl HistoryStore {
    /// Every task whose file was written since `since` (milliseconds since the epoch), with
    /// all its turns; the caller picks the turns of the window. Side chats are left out, as
    /// in the search. A file that cannot be read is skipped.
    pub fn recent_turns(&self, since: i64, cache: &TurnCache) -> anyhow::Result<Vec<SessionTurns>> {
        let store = self.clone().with_agy();
        let mut found = Vec::new();
        let mut looked_at = HashSet::new();
        for session in store.sessions()? {
            let (file, kind, record) = match &session.kind {
                Kind::Thread(record) => {
                    if truthy(&record["ab"]) {
                        continue;
                    }
                    let id = record["id"].as_str().unwrap_or_default();
                    let file = store.home.join("threads").join(format!("{id}.json"));
                    (file, TaskKind::Rpi, Some(record))
                }
                Kind::Terminal(record) => match store.claude_file(record) {
                    Ok(Some(file)) => (file, TaskKind::Cl, Some(record)),
                    _ => continue,
                },
                Kind::Team(file) => (file.clone(), TaskKind::Cl, None),
                Kind::Codex(id) => {
                    let file = store.home.join("codex-tasks").join(format!("{id}.json"));
                    (file, TaskKind::Gp, None)
                }
                Kind::Agy(id) => {
                    let file = store.home.join("agy-tasks").join(format!("{id}.json"));
                    (file, TaskKind::Ag, None)
                }
            };
            if !written_since(&file, since) {
                continue;
            }
            looked_at.insert(file.clone());
            let id = session
                .id
                .split_once(':')
                .map_or("", |(_, id)| id)
                .to_string();
            let parsed = cache.get(&file, || match &session.kind {
                Kind::Terminal(_) => Ok(Parsed {
                    title: String::new(),
                    workspace: None,
                    hidden: false,
                    turns: Arc::new(claude::turns(&file)?),
                }),
                _ => {
                    let saved = read_json(&file)?.unwrap_or_default();
                    let named = saved["id"].as_str() == Some(&id);
                    let hidden = match &session.kind {
                        Kind::Codex(_) => {
                            truthy(&saved["sideChat"]) || truthy(&saved["ab"]) || !named
                        }
                        Kind::Agy(_) => !named,
                        _ => false,
                    };
                    Ok(Parsed {
                        title: saved["title"].as_str().unwrap_or_default().to_string(),
                        workspace: saved["workspace"].as_str().map(str::to_string),
                        hidden,
                        turns: Arc::new(saved_turns(&saved["turns"], kind)),
                    })
                }
            });
            let Some(parsed) = parsed else {
                continue;
            };
            if parsed.hidden {
                continue;
            }
            let title = record
                .and_then(|record| record["title"].as_str())
                .unwrap_or(&parsed.title);
            let title = match (title, &session.kind) {
                ("", Kind::Team(_)) => "Claude team child",
                (title, _) => title,
            };
            let workspace = record
                .and_then(|record| record["workspace"].as_str())
                .map(str::to_string)
                .or(parsed.workspace);
            let Some(workspace) = workspace else {
                continue;
            };
            found.push(SessionTurns {
                id: session.id.clone(),
                kind,
                title: title.to_string(),
                workspace,
                turns: parsed.turns,
            });
        }
        cache.keep_only(&looked_at);
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_saved_turn_keeps_the_words_failures_and_skills_but_no_tool_io_or_thoughts() {
        let turns = json!([{
            "id": "t1", "startedAt": 1000, "status": "done", "stopReason": "end_turn",
            "user": { "text": " /kfix 直して " },
            "items": [
                { "type": "thought", "id": "a", "text": "SECRET THOUGHT" },
                { "type": "agent", "id": "b", "text": "まず読みます" },
                { "type": "tool", "id": "c", "name": "skill", "kind": "other", "status": "completed",
                  "input": { "name": "kfix" }, "output": "SKILL BODY" },
                { "type": "tool", "id": "d", "name": "sh", "kind": "execute", "status": "failed",
                  "input": { "command": "cat C:\\x\\skills\\other\\SKILL.md" }, "output": "TOOL OUTPUT" },
                { "type": "steer", "id": "e", "text": "急いで", "at": 1500 },
                { "type": "agent", "id": "f", "text": "直しました" },
            ],
        }, {
            "id": "t2", "startedAt": 2000, "status": "error", "stopReason": "cancelled",
            "user": { "text": "次" }, "items": [], "revertedBy": "t3",
        }]);
        let records = saved_turns(&turns, TaskKind::Rpi);
        assert_eq!(records.len(), 2);
        let first = &records[0];
        assert_eq!(first.at, Some(1000));
        assert_eq!(first.request, "/kfix 直して");
        assert_eq!(first.steers, ["急いで"]);
        assert_eq!(first.reply, "直しました");
        assert_eq!(first.failed_tools, ["sh"]);
        assert_eq!(first.loaded, ["kfix"]);
        // Rpi loads skills with its tool; reading a SKILL.md is ordinary work there.
        assert!(first.read.is_empty());
        assert_eq!(first.ending, Ending::Done);
        let shown = format!("{records:?}");
        for hidden in ["SECRET THOUGHT", "SKILL BODY", "TOOL OUTPUT", "cat C:"] {
            assert!(!shown.contains(hidden), "{hidden}");
        }
        assert_eq!(records[1].ending, Ending::Cancelled);
        assert!(records[1].reverted);
    }

    #[test]
    fn the_cache_forgets_removed_tasks() {
        let home = std::env::temp_dir().join(format!("ad-history-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("threads")).unwrap();
        let task = |id: &str| json!({ "id": id, "title": id, "workspace": "C:/w" });
        let write_index = |ids: &[&str]| {
            let threads: Vec<Value> = ids.iter().map(|id| task(id)).collect();
            std::fs::write(
                home.join("threads.json"),
                json!({ "threads": threads }).to_string(),
            )
            .unwrap();
        };
        for id in ["a", "b"] {
            let turns = json!({ "id": id, "turns": [{ "id": "t", "startedAt": 1,
                "status": "done", "user": { "text": "hi" }, "items": [] }] });
            std::fs::write(
                home.join("threads").join(format!("{id}.json")),
                turns.to_string(),
            )
            .unwrap();
        }
        write_index(&["a", "b"]);
        let store = HistoryStore::new(&home, "", None);
        let cache = TurnCache::default();
        assert_eq!(store.recent_turns(0, &cache).unwrap().len(), 2);
        assert_eq!(cache.len(), 2);

        write_index(&["a"]);
        assert_eq!(store.recent_turns(0, &cache).unwrap().len(), 1);
        assert_eq!(cache.len(), 1);
        // Out of the window: nothing is read, and nothing kept.
        let tomorrow = chrono::Utc::now().timestamp_millis() + 86_400_000;
        assert!(store.recent_turns(tomorrow, &cache).unwrap().is_empty());
        assert_eq!(cache.len(), 0);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn codex_and_antigravity_load_a_skill_by_reading_its_file() {
        let turns = json!([{
            "startedAt": "1796013409883", "status": "done", "stopReason": "done",
            "user": { "text": "$hodomia で解析" },
            "items": [
                { "type": "tool", "name": "shell", "kind": "execute", "status": "completed",
                  "input": "{\"command\": \"Get-Content 'C:\\\\Users\\\\u\\\\.codex\\\\skills\\\\hodomia\\\\SKILL.md'\"}" },
                { "type": "tool", "name": "read", "kind": "read", "status": "completed",
                  "input": { "path": "C:/Users/u/.codex/skills/forma/SKILL.md" } },
                { "type": "tool", "name": "edit", "kind": "edit", "status": "completed",
                  "input": { "path": "C:/Users/u/.codex/skills/edited/SKILL.md" } },
            ],
        }]);
        let records = saved_turns(&turns, TaskKind::Gp);
        assert_eq!(records[0].at, Some(1_796_013_409_883));
        assert_eq!(records[0].read, ["hodomia", "forma"]);
        assert_eq!(records[0].ending, Ending::Done);
    }
}
