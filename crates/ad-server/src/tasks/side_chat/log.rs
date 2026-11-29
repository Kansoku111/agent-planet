//! What a side chat tells its model about the task beside it (the old side-chat-log.js). The
//! model gets an excerpt of the finished turns with the first question, and with every
//! question the task's activity since then. A cursor records what was told, so that each
//! question adds only what changed, such as a tool call that has ended since.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tasks::model::{Item, Turn, TurnStatus};

/// The longest log one question carries; older lines go first when there is more.
const LOG_BUDGET: usize = 40_000;
const EXCERPT_BUDGET: usize = 24_000;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Whole {
    #[serde(rename = "all")]
    All,
}

/// How much of one turn was told.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum Seen {
    Whole(Whole),
    Part {
        #[serde(default)]
        user: bool,
        #[serde(default)]
        end: Option<String>,
        /// Item ID → what the item looked like when it was told.
        #[serde(default)]
        items: BTreeMap<String, String>,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Cursor {
    #[serde(default)]
    pub turns: BTreeMap<String, Seen>,
}

impl Cursor {
    /// A cursor that counts the finished turns as told: the excerpt stands for them.
    pub fn after_finished(turns: &[Turn]) -> Self {
        Cursor {
            turns: finished(turns)
                .map(|turn| (turn.id.clone(), Seen::Whole(Whole::All)))
                .collect(),
        }
    }
}

fn finished(turns: &[Turn]) -> impl DoubleEndedIterator<Item = &Turn> {
    turns
        .iter()
        .filter(|turn| turn.status != TurnStatus::Running)
}

fn status_name(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::Running => "running",
        TurnStatus::Done => "done",
        TurnStatus::Cancelled => "cancelled",
        TurnStatus::Error => "error",
    }
}

/// `text`, with how much was cut off when it is longer than `max` characters.
fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!(
            "{}… ({} more characters)",
            &text[..at],
            text[at..].chars().count()
        ),
        None => text.to_string(),
    }
}

/// The text of a field, empty when it has none.
fn field<'a>(item: &'a Value, name: &str) -> &'a str {
    item[name].as_str().unwrap_or_default()
}

/// What an item looked like when it was told: a change in it is told again.
fn signature(item: &Value) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        field(item, "status"),
        field(item, "decision"),
        field(item, "text").len(),
        field(item, "output").len(),
        item["entries"].as_array().map_or(0, Vec::len),
    )
}

/// One item as lines of the log. Items are read as JSON, which also covers the kinds only the
/// old app wrote (`plan`).
fn item_lines(item: &Value) -> Vec<String> {
    let text = field(item, "text").trim();
    match field(item, "type") {
        "agent" if !text.is_empty() => vec![format!("Assistant: {}", clip(text, 4000))],
        "thought" if !text.is_empty() => {
            vec![format!("Assistant (thinking): {}", clip(text, 800))]
        }
        "steer" => vec![format!(
            "User (added while the task worked): {}",
            clip(field(item, "text"), 2000)
        )],
        "notice" if !text.is_empty() => vec![format!("Notice: {}", clip(text, 500))],
        "plan" => {
            let entries = item["entries"].as_array().cloned().unwrap_or_default();
            if entries.is_empty() {
                return Vec::new();
            }
            let mut lines = vec!["Plan:".to_string()];
            lines.extend(entries.iter().map(|entry| {
                format!(
                    "  [{}] {}",
                    field(entry, "status"),
                    clip(field(entry, "content"), 300)
                )
            }));
            lines
        }
        "tool" => {
            let input = match &item["input"] {
                Value::Null => String::new(),
                Value::String(input) => clip(input, 800),
                other => clip(&other.to_string(), 800),
            };
            let status = match (field(item, "decision"), field(item, "status")) {
                ("rejected", _) => "rejected",
                (_, "") => "unknown",
                (_, status) => status,
            };
            let name = item["name"].as_str().unwrap_or("tool");
            let input = if input.is_empty() {
                input
            } else {
                format!(": {input}")
            };
            let mut lines = vec![format!("Tool {name} ({status}){input}")];
            let output = field(item, "output");
            if !output.is_empty() {
                lines.push(format!(
                    "  result: {}",
                    clip(output, 2000).replace('\n', "\n  ")
                ));
            }
            lines
        }
        _ => Vec::new(),
    }
}

fn values(items: &[Item]) -> impl Iterator<Item = Value> + '_ {
    items
        .iter()
        .filter_map(|item| serde_json::to_value(item).ok())
}

/// The activity the cursor has not told yet, oldest first, and the cursor that counts it as
/// told. Turns no longer in `turns` drop out of the cursor.
pub fn activity(turns: &[Turn], cursor: &Cursor) -> (String, Cursor) {
    let mut next = Cursor::default();
    let mut lines: Vec<String> = Vec::new();
    for turn in turns {
        let (mut user, mut end, mut told) = match cursor.turns.get(&turn.id) {
            Some(Seen::Whole(_)) => {
                next.turns.insert(turn.id.clone(), Seen::Whole(Whole::All));
                continue;
            }
            Some(Seen::Part { user, end, items }) => (*user, end.clone(), items.clone()),
            None => (false, None, BTreeMap::new()),
        };
        if !user {
            lines.push(String::new());
            lines.push(format!("User: {}", clip(&turn.user.text, 4000)));
            user = true;
        }
        for item in values(&turn.items) {
            let id = field(&item, "id").to_string();
            let looks = signature(&item);
            if told.get(&id) == Some(&looks) {
                continue;
            }
            told.insert(id, looks);
            lines.extend(item_lines(&item));
        }
        let status = status_name(turn.status);
        let running = turn.status == TurnStatus::Running;
        if !running && end.as_deref() != Some(status) {
            let why = turn
                .error
                .as_ref()
                .map(|error| format!(" — {}", clip(&error.message, 300)))
                .unwrap_or_default();
            lines.push(format!("(This turn ended: {status}{why})"));
            end = Some(status.to_string());
        }
        let seen = match running {
            true => Seen::Part {
                user,
                end,
                items: told,
            },
            false => Seen::Whole(Whole::All),
        };
        next.turns.insert(turn.id.clone(), seen);
    }
    let first = lines.iter().position(|line| !line.is_empty()).unwrap_or(0);
    (within(lines[first..].join("\n"), LOG_BUDGET), next)
}

/// The end of a log that is too long, from a whole line on.
fn within(text: String, budget: usize) -> String {
    let length = text.chars().count();
    if length <= budget {
        return text;
    }
    let left_out = length - budget;
    let kept: String = text.chars().skip(left_out).collect();
    let from = kept.find('\n').map_or(0, |at| at + 1);
    format!(
        "({left_out} earlier characters of activity left out)\n{}",
        &kept[from..]
    )
}

fn clip_short(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

/// The finished turns as an excerpt: what a side chat starts from, as it cannot copy the
/// conversation (the old `conversationExcerpt`).
pub fn excerpt(turns: &[Turn]) -> String {
    let mut parts = Vec::new();
    let mut used = 0;
    for turn in finished(turns).rev() {
        // The reply is every message after the last tool call; earlier ones are narration.
        let after_tools = turn
            .items
            .iter()
            .rposition(|item| matches!(item, Item::Tool(_)))
            .map_or(0, |at| at + 1);
        let answer: Vec<&str> = turn.items[after_tools..]
            .iter()
            .filter_map(|item| match item {
                Item::Agent(text) if !text.text.is_empty() => Some(text.text.as_str()),
                _ => None,
            })
            .collect();
        let tools = turn
            .items
            .iter()
            .filter(|item| matches!(item, Item::Tool(_)))
            .count();
        let mut entry = vec![format!("User: {}", clip_short(&turn.user.text, 2000))];
        entry.extend(turn.items.iter().filter_map(|item| match item {
            Item::Steer(steer) if !steer.text.is_empty() => Some(format!(
                "User (while the assistant worked): {}",
                clip_short(&steer.text, 1000)
            )),
            _ => None,
        }));
        entry.push(match answer.is_empty() {
            false => format!("Assistant: {}", clip_short(&answer.join("\n\n"), 3000)),
            true => {
                let status = match turn.status {
                    TurnStatus::Done => "no reply text",
                    other => status_name(other),
                };
                format!("Assistant: ({status})")
            }
        });
        if tools > 0 {
            let plural = if tools == 1 { "" } else { "s" };
            entry.push(format!(
                "(the assistant used {tools} tool call{plural} in this turn)"
            ));
        }
        let entry = entry.join("\n");
        let length = entry.chars().count();
        if used + length > EXCERPT_BUDGET {
            break;
        }
        used += length;
        parts.push(entry);
    }
    parts.reverse();
    parts.join("\n\n")
}

/// The context a question goes with. `excerpt` stands in for the conversation, with the first
/// question only.
pub fn context(title: &str, running: bool, log: &str, excerpt: Option<&str>) -> String {
    let doing = if running {
        "is still working"
    } else {
        "is idle"
    };
    let mut parts = vec![
        format!(
            "[Agent Desk side chat] The user opened this side chat beside their task \"{}\" to ask about it while it {doing}.",
            clip(title, 200)
        ),
        "Answer the question below. This chat is read-only: do not change files and do not carry on, redo or take over the task's work.".to_string(),
    ];
    if let Some(excerpt) = excerpt.filter(|excerpt| !excerpt.is_empty()) {
        parts.extend([
            "<task_conversation>".into(),
            excerpt.to_string(),
            "</task_conversation>".into(),
        ]);
    }
    if !log.is_empty() {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        parts.extend([
            format!("<task_activity as_of=\"{now}\">"),
            log.to_string(),
            "</task_activity>".into(),
        ]);
    } else if excerpt.is_none() {
        parts.push("(No new activity in the task since your last answer.)".into());
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn turn(id: &str, status: &str, items: Value) -> Turn {
        serde_json::from_value(json!({
            "id": id, "startedAt": 1, "status": status,
            "user": { "text": format!("依頼 {id}") }, "items": items,
        }))
        .unwrap()
    }

    fn tool(status: &str, output: Option<&str>) -> Value {
        json!({ "type": "tool", "id": "c1", "name": "read", "kind": "read",
                "status": status, "input": { "file_path": "a.txt" }, "output": output })
    }

    #[test]
    fn a_question_tells_only_what_changed() {
        let done = turn(
            "t1",
            "done",
            json!([
                { "type": "agent", "id": "a", "text": "終わりました" },
            ]),
        );
        let running = turn("t2", "running", json!([tool("in_progress", None)]));
        let turns = vec![done.clone(), running];
        let (log, cursor) = activity(&turns, &Cursor::after_finished(&turns));
        assert_eq!(
            log,
            "User: 依頼 t2\nTool read (in_progress): {\"file_path\":\"a.txt\"}"
        );
        // Nothing new.
        assert_eq!(activity(&turns, &cursor).0, "");

        // The call ended and the turn with it.
        let ended = turn("t2", "done", json!([tool("completed", Some("一行\n二行"))]));
        let turns = vec![done, ended];
        let (log, cursor) = activity(&turns, &cursor);
        assert_eq!(
            log,
            "Tool read (completed): {\"file_path\":\"a.txt\"}\n  result: 一行\n  二行\n(This turn ended: done)"
        );
        assert_eq!(cursor.turns["t2"], Seen::Whole(Whole::All));
        assert_eq!(activity(&turns, &cursor).0, "");
    }

    #[test]
    fn the_cursor_is_saved_as_the_old_app_saved_it() {
        let saved = json!({ "turns": {
            "a": "all",
            "b": { "user": true, "end": null, "items": { "x": "completed||0|2|0" } },
        } });
        let cursor: Cursor = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(serde_json::to_value(&cursor).unwrap(), saved);
    }

    #[test]
    fn a_long_log_keeps_its_end() {
        let long = format!("{}\nlast line", "あ".repeat(LOG_BUDGET));
        let kept = within(long, LOG_BUDGET);
        assert_eq!(
            kept,
            "(10 earlier characters of activity left out)\nlast line"
        );
    }

    #[test]
    fn the_excerpt_holds_replies_and_counts_tools() {
        let turns = vec![
            turn(
                "t1",
                "done",
                json!([
                    { "type": "agent", "id": "a", "text": "調べます" },
                    tool("completed", Some("x")),
                    { "type": "agent", "id": "b", "text": "分かりました" },
                ]),
            ),
            turn("t2", "cancelled", json!([])),
            turn("t3", "running", json!([])),
        ];
        assert_eq!(
            excerpt(&turns),
            "User: 依頼 t1\nAssistant: 分かりました\n(the assistant used 1 tool call in this turn)\n\n\
             User: 依頼 t2\nAssistant: (cancelled)"
        );
    }

    #[test]
    fn only_the_first_question_carries_the_conversation() {
        let first = context("題", true, "", Some("User: x"));
        assert!(first.contains("while it is still working"));
        assert!(first.contains("<task_conversation>\nUser: x\n</task_conversation>"));
        assert!(!first.contains("No new activity"));
        let later = context("題", false, "", None);
        assert!(later.ends_with("(No new activity in the task since your last answer.)"));
    }
}
