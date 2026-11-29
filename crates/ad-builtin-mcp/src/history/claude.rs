//! The text of a Claude Code transcript (the old claude-transcript.js `userText` and
//! history.js `claudeMessages`): what the user typed and what Claude answered, without
//! reminders, command output, thinking or tool calls.

use std::io::{BufRead, BufReader};
use std::path::Path;

use serde_json::Value;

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

/// All messages of a transcript, and how many lines could not be read. Unlike a window
/// showing the latest turns, this reads the older ones too.
pub(crate) fn messages(file: &Path) -> std::io::Result<(Vec<Message>, usize)> {
    let mut reader = BufReader::new(std::fs::File::open(file)?);
    let mut messages = Vec::new();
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
            Ok(entry) => messages.extend(message_of(&entry)),
            Err(_) => skipped += 1,
        }
    }
    Ok((messages, skipped))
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
}
