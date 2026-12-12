//! The turns of every kind of task, as the improvement of a skill or of AGENTS.md reads them
//! (docs/spec/features.md 2.4「スキルと AGENTS.md の改善」). Like the search it never returns
//! tool inputs, tool outputs or thoughts: of a tool call only its name when it failed, and
//! the name of a skill it loaded. No model is asked; the browser asks for it.
//!
//! Files written more than the window ago are not opened (a turn is saved after it starts),
//! and a file read once is kept until it changes: Claude Code's transcripts alone can be
//! hundreds of megabytes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::claude;
use super::store::{HistoryStore, Kind, read_json, safe_id, truthy};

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
    /// The ID the window shows the turn under: this app's saved turn, or the entry that
    /// starts a Claude Code turn (ad-claude's transcript names its turns the same way).
    pub id: Option<String>,
    /// How many times the conversation was compacted during the turn.
    pub compactions: usize,
    /// The PTC `js` calls that ended in the turn.
    pub js_calls: usize,
    /// For each of them that says so, how often it called each helper (`ops` of
    /// ptc/engine/PROTOCOL.md). Calls saved before 2026-12-12, cut off by a timeout or lost with
    /// the engine have none.
    pub js_ops: Vec<BTreeMap<String, u64>>,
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

/// Rpi's note that it compacted the conversation (tasks/run.rs). Notes saved before the
/// `compaction` mark (2026-12-11) are known by their words.
fn compaction_notice(item: &Value) -> bool {
    item["compaction"] == Value::Bool(true)
        || item["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("古い会話を要約しました"))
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
            id: turn["id"].as_str().map(str::to_string),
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
                Some("notice") if compaction_notice(item) => record.compactions += 1,
                Some("tool") => {
                    let name = item["name"].as_str().unwrap_or_default();
                    // Codex's own compaction, which GP saves as a tool item.
                    if name == "contextCompaction" {
                        record.compactions += 1;
                        continue;
                    }
                    if item["status"] == "failed" {
                        record.failed_tools.push(name.to_string());
                    }
                    // A cell's commands are items of their own (`sh` under `parentCallId`).
                    let ended = matches!(item["status"].as_str(), Some("completed" | "failed"));
                    if name == "js" && ended && item["parentCallId"].is_null() {
                        record.js_calls += 1;
                        if let Some(ops) = item["ops"].as_object() {
                            let ops = ops
                                .iter()
                                .filter_map(|(name, n)| Some((name.clone(), n.as_u64()?)));
                            record.js_ops.push(ops.collect());
                        }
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
                Kind::Terminal(_) => read_transcript(&file),
                _ => read_saved(&file, kind, |saved| {
                    let named = saved["id"].as_str() == Some(&id);
                    match &session.kind {
                        Kind::Codex(_) => {
                            truthy(&saved["sideChat"]) || truthy(&saved["ab"]) || !named
                        }
                        Kind::Agy(_) => !named,
                        _ => false,
                    }
                }),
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

/// A Claude Code transcript: its title and folder are in this app's record of the task.
fn read_transcript(file: &Path) -> anyhow::Result<Parsed> {
    Ok(Parsed {
        title: String::new(),
        workspace: None,
        hidden: false,
        turns: Arc::new(claude::turns(file)?),
    })
}

/// A conversation this app saved.
fn read_saved(
    file: &Path,
    kind: TaskKind,
    hidden: impl FnOnce(&Value) -> bool,
) -> anyhow::Result<Parsed> {
    let saved = read_json(file)?.unwrap_or_default();
    Ok(Parsed {
        title: saved["title"].as_str().unwrap_or_default().to_string(),
        workspace: saved["workspace"].as_str().map(str::to_string),
        hidden: hidden(&saved),
        turns: Arc::new(saved_turns(&saved["turns"], kind)),
    })
}

/// How many files [`HistoryStore::task_turns`] keeps read. The panel shows one task at a
/// time; a Claude Code transcript can be hundreds of megabytes.
const TASK_FILES_KEPT: usize = 8;

impl HistoryStore {
    /// One task's turns, for its panel 「セッションのデータ」 (`kind`: `thread`, `terminal`,
    /// `codex` or `agy`). `None` while it has no saved conversation. Unlike
    /// [`HistoryStore::recent_turns`] it reads hidden tasks too: the window asks only for one
    /// it shows.
    pub fn task_turns(
        &self,
        kind: &str,
        id: &str,
        cache: &TurnCache,
    ) -> anyhow::Result<Option<SessionTurns>> {
        anyhow::ensure!(safe_id(id), "不正な ID です");
        let record = |file: &str, list: &str| -> anyhow::Result<Option<Value>> {
            let mut index = read_json(&self.home.join(file))?.unwrap_or_default();
            let Value::Array(records) = index[list].take() else {
                return Ok(None);
            };
            Ok(records
                .into_iter()
                .find(|record| record["id"].as_str() == Some(id)))
        };
        let saved = |folder: &str| self.home.join(folder).join(format!("{id}.json"));
        let (file, task_kind, record) = match kind {
            "thread" => (
                saved("threads"),
                TaskKind::Rpi,
                record("threads.json", "threads")?,
            ),
            "terminal" => {
                let Some(record) = record("terminals.json", "terminals")? else {
                    return Ok(None);
                };
                let Some(file) = self.claude_file(&record)? else {
                    return Ok(None);
                };
                (file, TaskKind::Cl, Some(record))
            }
            "codex" => (saved("codex-tasks"), TaskKind::Gp, None),
            "agy" => (saved("agy-tasks"), TaskKind::Ag, None),
            other => anyhow::bail!("不明な種類のタスクです: {other}"),
        };
        let parsed = cache.get(&file, || match task_kind {
            TaskKind::Cl => read_transcript(&file),
            _ => read_saved(&file, task_kind, |_| false),
        });
        if cache.len() > TASK_FILES_KEPT {
            cache.keep_only(&HashSet::from([file.clone()]));
        }
        let Some(parsed) = parsed else {
            return Ok(None);
        };
        let field = |key: &str| {
            record
                .as_ref()
                .and_then(|record| record[key].as_str())
                .map(str::to_string)
        };
        Ok(Some(SessionTurns {
            id: format!("{kind}:{id}"),
            kind: task_kind,
            title: field("title").unwrap_or(parsed.title),
            workspace: field("workspace").or(parsed.workspace).unwrap_or_default(),
            turns: parsed.turns,
        }))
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
    fn ptc_calls_keep_their_helper_counts_and_their_commands_are_not_calls() {
        let turns = json!([{
            "id": "t1", "status": "done", "user": { "text": "x" },
            "items": [
                { "type": "tool", "id": "a", "name": "js", "status": "completed",
                  "input": { "code": "SECRET CODE" }, "ops": { "view": 3, "sh": 1 } },
                { "type": "tool", "id": "a/sh-1", "parentCallId": "a", "name": "sh", "status": "completed" },
                // Saved before the count, or cut off by a timeout.
                { "type": "tool", "id": "b", "name": "js", "status": "failed" },
                { "type": "tool", "id": "c", "name": "js", "status": "in_progress" },
            ],
        }]);
        let records = saved_turns(&turns, TaskKind::Rpi);
        assert_eq!(records[0].js_calls, 2);
        let counted = BTreeMap::from([("sh".to_string(), 1), ("view".to_string(), 3)]);
        assert_eq!(records[0].js_ops, [counted]);
        assert!(!format!("{records:?}").contains("SECRET CODE"));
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

    #[test]
    fn a_turn_keeps_its_id_and_counts_its_compactions() {
        let turns = json!([{
            "id": "t1", "status": "done", "user": { "text": "a" },
            "items": [
                { "type": "notice", "id": "n1", "level": "info",
                  "text": "会話が長くなったため、古い部分を要約しています…" },
                { "type": "notice", "id": "n2", "level": "info",
                  "text": "古い会話を要約しました（約 9 → 1 トークン）。" },
                { "type": "notice", "id": "n3", "level": "info", "text": "x", "compaction": true },
                { "type": "tool", "id": "c", "name": "contextCompaction", "kind": "other",
                  "status": "failed" },
            ],
        }]);
        let records = saved_turns(&turns, TaskKind::Gp);
        assert_eq!(records[0].id.as_deref(), Some("t1"));
        assert_eq!(records[0].compactions, 3);
        // Codex's compaction is not one of the turn's tools.
        assert!(records[0].failed_tools.is_empty());
    }

    #[test]
    fn one_task_is_read_by_its_kind_and_id() {
        let home = std::env::temp_dir().join(format!("ad-history-task-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for folder in ["threads", "codex-tasks"] {
            std::fs::create_dir_all(home.join(folder)).unwrap();
        }
        let write = |path: &str, value: Value| {
            std::fs::write(home.join(path), value.to_string()).unwrap();
        };
        write(
            "threads.json",
            json!({ "threads": [{ "id": "t", "title": "T", "workspace": "C:/w" }] }),
        );
        write(
            "threads/t.json",
            json!({ "id": "t", "turns": [{ "id": "x", "user": { "text": "hi" }, "items": [
                { "type": "tool", "id": "s", "name": "skill", "kind": "other",
                  "status": "completed", "input": { "name": "kfix" } },
            ] }] }),
        );
        write(
            "codex-tasks/g.json",
            json!({ "id": "g", "title": "G", "workspace": "C:/g", "turns": [] }),
        );
        let transcript = home.join("c.jsonl");
        let lines = [
            json!({ "type": "user", "uuid": "u1", "message": { "content": "hi" } }),
            json!({ "type": "system", "subtype": "compact_boundary", "uuid": "b1" }),
            json!({ "type": "user", "isCompactSummary": true, "message": { "content": "SUMMARY" } }),
        ];
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(&transcript, text.join("\n")).unwrap();
        write(
            "terminals.json",
            json!({ "terminals": [{ "id": "c", "title": "C", "workspace": "C:/c",
                "transcriptPath": transcript.to_string_lossy() }] }),
        );
        let store = HistoryStore::new(&home, "", None);
        let cache = TurnCache::default();

        let thread = store.task_turns("thread", "t", &cache).unwrap().unwrap();
        assert_eq!((thread.kind, thread.title.as_str()), (TaskKind::Rpi, "T"));
        assert_eq!(thread.workspace, "C:/w");
        assert_eq!(thread.turns[0].id.as_deref(), Some("x"));
        assert_eq!(thread.turns[0].loaded, ["kfix"]);

        let codex = store.task_turns("codex", "g", &cache).unwrap().unwrap();
        assert_eq!(
            (codex.kind, codex.workspace.as_str()),
            (TaskKind::Gp, "C:/g")
        );

        let terminal = store.task_turns("terminal", "c", &cache).unwrap().unwrap();
        assert_eq!(terminal.kind, TaskKind::Cl);
        assert_eq!(terminal.turns.len(), 1);
        assert_eq!(terminal.turns[0].id.as_deref(), Some("u1"));
        assert_eq!(terminal.turns[0].compactions, 1);

        assert!(store.task_turns("agy", "none", &cache).unwrap().is_none());
        assert!(
            store
                .task_turns("terminal", "none", &cache)
                .unwrap()
                .is_none()
        );
        assert!(store.task_turns("thread", "../t", &cache).is_err());
        assert!(store.task_turns("team", "t", &cache).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }
}
