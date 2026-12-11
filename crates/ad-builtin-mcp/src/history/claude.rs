//! The text of a Claude Code transcript (the old claude-transcript.js `userText` and
//! history.js `claudeMessages`): what the user typed and what Claude answered, without
//! reminders, command output, thinking or tool calls.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde_json::Value;

use super::scenes::{Ending, TurnRecord};
use super::store::{Message, Role, parse_time, short};

/// Lines longer than this (a pasted file, an image) are skipped.
const MAX_LINE: usize = 8 * 1024 * 1024;

/// Removes every `<system-reminder>…</system-reminder>`.
fn without_reminders(text: &str) -> String {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        match rest[start + OPEN.len()..].find(CLOSE) {
            Some(end) => {
                kept.push_str(&rest[..start]);
                rest = &rest[start + OPEN.len() + end + CLOSE.len()..];
            }
            None => break,
        }
    }
    kept.push_str(rest);
    kept
}

fn between<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].find(close)?;
    Some(&text[start..start + end])
}

/// Text Claude Code adds to the user's side: command output and notifications.
fn is_noise(text: &str) -> bool {
    [
        "<local-command-",
        "<task-notification",
        "<bash-stdout>",
        "<bash-stderr>",
    ]
    .iter()
    .any(|tag| text.starts_with(tag))
        || text
            .strip_prefix("<system-reminder>")
            .is_some_and(|rest| rest.trim().is_empty())
}

/// The text a user entry shows: slash and `!` shell commands as typed.
pub(crate) fn user_text(content: &Value) -> String {
    let mut parts: Vec<&str> = Vec::new();
    match content {
        Value::String(text) => parts.push(text),
        Value::Array(blocks) => {
            for block in blocks {
                match (block["type"].as_str(), block["text"].as_str()) {
                    (Some("text"), Some(text)) => parts.push(text),
                    (Some("image"), _) => parts.push("[画像]"),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let mut shown = Vec::new();
    for part in parts {
        let command =
            between(part, "<command-name>", "</command-name>").filter(|name| !name.contains('<'));
        if let Some(name) = command {
            let name = name.trim();
            let args = between(part, "<command-args>", "</command-args>")
                .map(str::trim)
                .filter(|args| !args.is_empty());
            shown.push(match args {
                Some(args) => format!("{name} {args}"),
                None => name.to_string(),
            });
            continue;
        }
        if let Some(shell) = between(part, "<bash-input>", "</bash-input>") {
            shown.push(format!("! {}", shell.trim()));
            continue;
        }
        let text = without_reminders(part);
        let text = text.trim();
        if !text.is_empty() && !is_noise(text) {
            shown.push(text.to_string());
        }
    }
    shown.join("\n\n")
}

fn assistant_text(content: &Value) -> String {
    content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block["type"] == "text")
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn truthy(value: &Value) -> bool {
    !matches!(value, Value::Null | Value::Bool(false))
}

fn message_of(entry: &Value) -> Option<Message> {
    if ["isSidechain", "isMeta", "isCompactSummary"]
        .iter()
        .any(|key| truthy(&entry[*key]))
    {
        return None;
    }
    let (role, text) = match entry["type"].as_str()? {
        "user" => {
            let content = &entry["message"]["content"];
            let tool_result = content
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"));
            if tool_result {
                return None;
            }
            (Role::User, user_text(content))
        }
        "assistant" => (
            Role::Assistant,
            assistant_text(&entry["message"]["content"]),
        ),
        "attachment" => {
            let attachment = &entry["attachment"];
            let typed = attachment["type"] == "queued_command"
                && attachment["commandMode"] == "prompt"
                && attachment["origin"]["kind"] == "human";
            if !typed {
                return None;
            }
            (Role::User, user_text(&attachment["prompt"]))
        }
        _ => return None,
    };
    (!text.trim().is_empty()).then(|| Message {
        role,
        text,
        at: entry["timestamp"].as_str().and_then(parse_time),
        turn_id: short(entry["uuid"].as_str().unwrap_or_default(), 128),
        reverted: false,
    })
}

/// The lines of a transcript that are JSON and not too long; the others are skipped.
fn entries(file: &Path, mut each: impl FnMut(Value)) -> std::io::Result<usize> {
    let mut reader = BufReader::new(std::fs::File::open(file)?);
    let mut skipped = 0;
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        if line.is_empty() {
            continue;
        }
        if line.len() > MAX_LINE {
            skipped += 1;
            continue;
        }
        match serde_json::from_slice::<Value>(&line) {
            Ok(entry) => each(entry),
            Err(_) => skipped += 1,
        }
    }
    Ok(skipped)
}

/// All messages of a transcript, and how many lines could not be read. Unlike a window
/// showing the latest turns, this reads the older ones too.
pub(crate) fn messages(file: &Path) -> std::io::Result<(Vec<Message>, usize)> {
    let mut messages = Vec::new();
    let skipped = entries(file, |entry| messages.extend(message_of(&entry)))?;
    Ok((messages, skipped))
}

/// What Claude Code puts on the user's side when it loads a skill, for the Skill tool or a
/// `/name`: `Base directory for this skill: <folder>`.
const SKILL_BASE: &str = "Base directory for this skill:";

fn texts_of(content: &Value) -> Vec<&str> {
    match content {
        Value::String(text) => vec![text],
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect(),
        _ => Vec::new(),
    }
}

/// The skill a loaded skill's text names by its folder.
fn loaded_skill(text: &str) -> Option<&str> {
    let folder = text.trim_start().strip_prefix(SKILL_BASE)?;
    let folder = folder.lines().next()?.trim().trim_end_matches(['/', '\\']);
    folder
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
}

#[derive(Default)]
struct Turns {
    done: Vec<TurnRecord>,
    current: Option<TurnRecord>,
    /// The last stop reason of the current turn, and whether the user interrupted it.
    stop: Option<String>,
    interrupted: bool,
    tools: HashMap<String, String>,
}

impl Turns {
    fn close(&mut self) {
        if let Some(mut turn) = self.current.take() {
            turn.ending = if self.interrupted {
                Ending::Cancelled
            } else {
                match self.stop.as_deref() {
                    Some("end_turn" | "stop_sequence") => Ending::Done,
                    Some("max_tokens") => Ending::MaxTokens,
                    Some("error") => Ending::Error,
                    _ => Ending::Unknown,
                }
            };
            self.done.push(turn);
        }
        self.stop = None;
        self.interrupted = false;
    }

    fn start(&mut self, request: String, at: Option<i64>, entry: &Value) {
        self.close();
        self.current = Some(TurnRecord {
            at,
            request,
            id: entry["uuid"].as_str().map(str::to_string),
            ..TurnRecord::default()
        });
    }

    fn add(&mut self, entry: &Value) {
        if ["isSidechain", "isCompactSummary"]
            .iter()
            .any(|key| truthy(&entry[*key]))
        {
            return;
        }
        let at = entry["timestamp"].as_str().and_then(parse_time);
        let content = &entry["message"]["content"];
        match entry["type"].as_str() {
            Some("user") if truthy(&entry["isMeta"]) => {
                let loaded: Vec<&str> = texts_of(content)
                    .into_iter()
                    .filter_map(loaded_skill)
                    .collect();
                if let Some(turn) = &mut self.current {
                    for name in loaded {
                        if !turn.loaded.iter().any(|seen| seen == name) {
                            turn.loaded.push(name.to_string());
                        }
                    }
                }
            }
            Some("user") => {
                let blocks = content.as_array().map(Vec::as_slice).unwrap_or_default();
                if blocks.iter().any(|block| block["type"] == "tool_result") {
                    for block in blocks {
                        let failed = block["type"] == "tool_result" && truthy(&block["is_error"]);
                        let name = block["tool_use_id"]
                            .as_str()
                            .and_then(|id| self.tools.get(id));
                        if let (true, Some(name), Some(turn)) = (failed, name, &mut self.current) {
                            turn.failed_tools.push(name.clone());
                        }
                    }
                    return;
                }
                let text = user_text(content);
                if text.starts_with("[Request interrupted by user") {
                    self.interrupted = true;
                } else if !text.trim().is_empty() {
                    self.start(text.trim().to_string(), at, entry);
                }
            }
            Some("attachment") => {
                let attachment = &entry["attachment"];
                let typed = attachment["type"] == "queued_command"
                    && attachment["commandMode"] == "prompt"
                    && attachment["origin"]["kind"] == "human";
                let text = user_text(&attachment["prompt"]);
                let text = text.trim();
                if !typed || text.is_empty() {
                    return;
                }
                match &mut self.current {
                    Some(turn) => turn.steers.push(text.to_string()),
                    None => self.start(text.to_string(), at, entry),
                }
            }
            Some("system") if entry["subtype"] == "compact_boundary" => {
                if let Some(turn) = &mut self.current {
                    turn.compactions += 1;
                }
            }
            Some("assistant") => {
                let Some(turn) = &mut self.current else {
                    return;
                };
                if truthy(&entry["isApiErrorMessage"]) {
                    self.stop = Some("error".into());
                    return;
                }
                for block in content.as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => {
                            let text = block["text"].as_str().unwrap_or_default().trim();
                            if !text.is_empty() {
                                turn.reply = text.to_string();
                            }
                        }
                        Some("tool_use") => {
                            let name = block["name"].as_str().unwrap_or_default();
                            if let Some(id) = block["id"].as_str() {
                                self.tools.insert(id.to_string(), name.to_string());
                            }
                            let skill = block["input"]["skill"].as_str().unwrap_or_default();
                            if name == "Skill"
                                && !skill.is_empty()
                                && !turn.loaded.iter().any(|seen| seen == skill)
                            {
                                turn.loaded.push(skill.to_string());
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(stop) = entry["message"]["stop_reason"].as_str() {
                    self.stop = Some(stop.to_string());
                }
            }
            _ => {}
        }
    }
}

/// The turns of a transcript for the improvement of skills (scenes.rs): a turn starts with
/// what the user typed; a message queued while Claude worked is a steer of it.
pub(crate) fn turns(file: &Path) -> std::io::Result<Vec<TurnRecord>> {
    let mut turns = Turns::default();
    entries(file, |entry| turns.add(&entry))?;
    turns.close();
    Ok(turns.done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn user_text_keeps_what_was_typed() {
        let text = |content: Value| user_text(&content);
        assert_eq!(text(json!("hello")), "hello");
        assert_eq!(
            text(
                json!([{ "type": "text", "text": "a <system-reminder>secret</system-reminder> b" },
                        { "type": "image" }])
            ),
            "a  b\n\n[画像]"
        );
        assert_eq!(
            text(json!(
                "<command-name>/review</command-name><command-args> 12 </command-args>"
            )),
            "/review 12"
        );
        assert_eq!(text(json!("<bash-input> ls </bash-input>")), "! ls");
        for noise in [
            "<local-command-stdout>x</local-command-stdout>",
            "<task-notification>x",
            "<bash-stdout>x</bash-stdout>",
            "<system-reminder>only</system-reminder>",
        ] {
            assert_eq!(text(json!(noise)), "", "{noise}");
        }
    }

    #[test]
    fn a_transcript_becomes_turns_with_skills_failures_and_endings() {
        let lines = [
            json!({ "type": "user", "timestamp": "2026-12-01T00:00:00Z",
                    "message": { "content": "<command-name>/kfix</command-name><command-args>直して</command-args>" } }),
            json!({ "type": "user", "isMeta": true,
                    "message": { "content": [{ "type": "text", "text": "Base directory for this skill: C:\\Users\\u\\.claude\\skills\\kfix\n\n# body SKILL BODY" }] } }),
            json!({ "type": "assistant", "message": { "stop_reason": "tool_use", "content": [
                { "type": "thinking", "thinking": "SECRET THOUGHT" },
                { "type": "tool_use", "id": "u1", "name": "Skill", "input": { "skill": "yomiyasu", "args": "ARGS" } },
                { "type": "tool_use", "id": "u2", "name": "Bash", "input": { "command": "TOOL INPUT" } },
            ] } }),
            json!({ "type": "user", "message": { "content": [
                { "type": "tool_result", "tool_use_id": "u2", "is_error": true, "content": "TOOL OUTPUT" },
                { "type": "tool_result", "tool_use_id": "u1", "content": "ok" },
            ] } }),
            json!({ "type": "attachment", "attachment": { "type": "queued_command", "commandMode": "prompt",
                    "origin": { "kind": "human" }, "prompt": "急いで" } }),
            json!({ "type": "assistant", "message": { "stop_reason": "end_turn",
                    "content": [{ "type": "text", "text": "直しました" }] } }),
            json!({ "type": "user", "timestamp": "2026-12-01T01:00:00Z", "message": { "content": "次" } }),
            json!({ "type": "assistant", "message": { "stop_reason": "tool_use", "content": [{ "type": "text", "text": "途中" }] } }),
            json!({ "type": "user", "message": { "content": [{ "type": "text", "text": "[Request interrupted by user]" }] } }),
        ];
        let file =
            std::env::temp_dir().join(format!("ad-history-turns-{}.jsonl", std::process::id()));
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(&file, text.join("\n")).unwrap();
        let turns = turns(&file).unwrap();
        let _ = std::fs::remove_file(&file);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].request, "/kfix 直して");
        assert_eq!(turns[0].at, parse_time("2026-12-01T00:00:00Z"));
        assert_eq!(turns[0].loaded, ["kfix", "yomiyasu"]);
        assert_eq!(turns[0].failed_tools, ["Bash"]);
        assert_eq!(turns[0].steers, ["急いで"]);
        assert_eq!(turns[0].reply, "直しました");
        assert_eq!(turns[0].ending, Ending::Done);
        assert_eq!(turns[1].reply, "途中");
        assert_eq!(turns[1].ending, Ending::Cancelled);
        let shown = format!("{turns:?}");
        for hidden in [
            "SECRET THOUGHT",
            "SKILL BODY",
            "TOOL OUTPUT",
            "TOOL INPUT",
            "ARGS",
        ] {
            assert!(!shown.contains(hidden), "{hidden}");
        }
    }
}
