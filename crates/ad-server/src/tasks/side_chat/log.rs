//! What a side chat tells its model about the task beside it (the old side-chat-log.js). The
//! model has the task's conversation up to some point (a copy of it, or an excerpt with the
//! first question), and with every question the task's activity since then. A cursor records
//! what was told, so that each question adds only what changed, such as a tool call that has
//! ended since.
//!
//! Team side chats use the same excerpt, activity and cursor for the team leader's
//! conversation, and read another member's conversation on demand through [`transcript`].
//!
//! Turns are read as JSON (`Turn` in web/src/types.ts): ordinary, GP and CL tasks share its
//! shape, which also covers the items only the old app wrote (`plan`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The longest log one question carries; older lines go first when there is more.
const LOG_BUDGET: usize = 40_000;
const EXCERPT_BUDGET: usize = 24_000;
/// The longest conversation one `team_conversation` call returns.
const TRANSCRIPT_BUDGET: usize = 24_000;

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
    /// A model that has seen the turns `seen` entirely: its copy of the conversation ends
    /// with them, or the excerpt stands for them.
    pub fn seeing<'a>(seen: impl IntoIterator<Item = &'a str>) -> Self {
        Cursor {
            turns: seen
                .into_iter()
                .map(|id| (id.to_string(), Seen::Whole(Whole::All)))
                .collect(),
        }
    }

    /// A model with a copy of the whole conversation as it is now, the running turn
    /// included.
    pub fn everything(turns: &[Value]) -> Self {
        let seen = |turn: &Value| match is_running(turn) {
            false => Seen::Whole(Whole::All),
            true => Seen::Part {
                user: true,
                end: None,
                items: items(turn)
                    .iter()
                    .map(|item| (field(item, "id").to_string(), signature(item)))
                    .collect(),
            },
        };
        Cursor {
            turns: turns
                .iter()
                .map(|turn| (field(turn, "id").to_string(), seen(turn)))
                .collect(),
        }
    }
}

pub fn is_running(turn: &Value) -> bool {
    turn["status"] == "running"
}

fn finished(turns: &[Value]) -> impl DoubleEndedIterator<Item = &Value> {
    turns.iter().filter(|turn| !is_running(turn))
}

/// The IDs of the turns that ended.
pub fn finished_ids(turns: &[Value]) -> Vec<String> {
    finished(turns)
        .map(|turn| field(turn, "id").to_string())
        .collect()
}

fn items(turn: &Value) -> &[Value] {
    turn["items"].as_array().map_or(&[], Vec::as_slice)
}

/// `text`, with how much was cut off when it is longer than `max` characters.
pub(super) fn clip(text: &str, max: usize) -> String {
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
fn field<'a>(value: &'a Value, name: &str) -> &'a str {
    value[name].as_str().unwrap_or_default()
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

/// One item as lines of the log.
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

/// The activity the cursor has not told yet, oldest first, and the cursor that counts it as
/// told. Turns no longer in `turns` drop out of the cursor.
pub fn activity(turns: &[Value], cursor: &Cursor) -> (String, Cursor) {
    let mut next = Cursor::default();
    let mut lines: Vec<String> = Vec::new();
    for turn in turns {
        let key = field(turn, "id").to_string();
        let (mut user, mut end, mut told) = match cursor.turns.get(&key) {
            Some(Seen::Whole(_)) => {
                next.turns.insert(key, Seen::Whole(Whole::All));
                continue;
            }
            Some(Seen::Part { user, end, items }) => (*user, end.clone(), items.clone()),
            None => (false, None, BTreeMap::new()),
        };
        if !user {
            lines.push(String::new());
            lines.push(format!(
                "User: {}",
                clip(field(&turn["user"], "text"), 4000)
            ));
            user = true;
        }
        for item in items(turn) {
            let id = field(item, "id").to_string();
            let looks = signature(item);
            if told.get(&id) == Some(&looks) {
                continue;
            }
            told.insert(id, looks);
            lines.extend(item_lines(item));
        }
        let status = field(turn, "status");
        let running = is_running(turn);
        if !running && end.as_deref() != Some(status) {
            let why = turn["error"]["message"]
                .as_str()
                .map(|message| format!(" — {}", clip(message, 300)))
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
        next.turns.insert(key, seen);
    }
    let first = lines.iter().position(|line| !line.is_empty()).unwrap_or(0);
    (within(lines[first..].join("\n"), LOG_BUDGET), next)
}

/// The end of a text that is too long, from a whole line on.
fn tail_within(text: String, budget: usize, what: &str) -> String {
    let length = text.chars().count();
    if length <= budget {
        return text;
    }
    let left_out = length - budget;
    let kept: String = text.chars().skip(left_out).collect();
    let from = kept.find('\n').map_or(0, |at| at + 1);
    format!(
        "({left_out} earlier characters of {what} left out)\n{}",
        &kept[from..]
    )
}

/// The end of a log that is too long, from a whole line on.
fn within(text: String, budget: usize) -> String {
    tail_within(text, budget, "activity")
}

/// One member's conversation as text for `team_conversation`: its latest `max_turns` turns,
/// with tool calls and results, bounded like a log.
pub fn transcript(turns: &[Value], max_turns: usize) -> String {
    let shown = turns.len().min(max_turns.max(1));
    let mut entries: Vec<String> = Vec::new();
    for turn in &turns[turns.len() - shown..] {
        let mut lines = vec![format!(
            "User: {}",
            clip(field(&turn["user"], "text"), 4000)
        )];
        for item in items(turn) {
            lines.extend(item_lines(item));
        }
        let status = field(turn, "status");
        if !status.is_empty() && status != "running" {
            let why = turn["error"]["message"]
                .as_str()
                .map(|message| format!(" — {}", clip(message, 300)))
                .unwrap_or_default();
            lines.push(format!("(This turn ended: {status}{why})"));
        }
        entries.push(lines.join("\n"));
    }
    let mut text = entries.join("\n\n");
    if entries.is_empty() {
        text = "(No turns in this conversation yet.)".into();
    } else if shown < turns.len() {
        text = format!(
            "(Showing the last {shown} of {} turns.)\n{text}",
            turns.len()
        );
    }
    tail_within(text, TRANSCRIPT_BUDGET, "conversation")
}

/// The finished turns as an excerpt: what a side chat without a copy of the conversation
/// starts from (the old `conversationExcerpt`).
pub fn excerpt(turns: &[Value]) -> String {
    let mut parts = Vec::new();
    let mut used = 0;
    for turn in finished(turns).rev() {
        let items = items(turn);
        // The reply is every message after the last tool call; earlier ones are narration.
        let after_tools = items
            .iter()
            .rposition(|item| item["type"] == "tool")
            .map_or(0, |at| at + 1);
        let answer: Vec<&str> = items[after_tools..]
            .iter()
            .filter(|item| item["type"] == "agent")
            .map(|item| field(item, "text"))
            .filter(|text| !text.is_empty())
            .collect();
        let tools = items.iter().filter(|item| item["type"] == "tool").count();
        let asked = ad_core::clip(field(&turn["user"], "text"), 2000);
        let mut entry = vec![format!("User: {asked}")];
        let added = items
            .iter()
            .filter(|item| item["type"] == "steer" && !field(item, "text").is_empty());
        entry.extend(added.map(|item| {
            let text = ad_core::clip(field(item, "text"), 1000);
            format!("User (while the assistant worked): {text}")
        }));
        entry.push(match answer.is_empty() {
            false => format!("Assistant: {}", ad_core::clip(&answer.join("\n\n"), 3000)),
            true => {
                let status = match field(turn, "status") {
                    "done" => "no reply text",
                    other => other,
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

/// What the model has of the task's conversation when a question reaches it.
#[derive(Clone, Copy, Debug)]
pub enum Given<'a> {
    /// The first question after a copy of it. `while_working`: copied while the task worked,
    /// the unfinished turn included.
    Copy { while_working: bool },
    /// The first question: this excerpt of its finished turns stands in for it.
    Excerpt(&'a str),
    /// A later question: what the earlier ones brought.
    Earlier,
}

/// The context a question goes with.
pub fn context(title: &str, running: bool, log: &str, given: Given<'_>) -> String {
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
    match given {
        Given::Copy { while_working } => {
            parts.push("The conversation above is a copy of that task's conversation.".into());
            if while_working {
                parts.push("It was copied while the task was working: a tool call that looks interrupted or unanswered there may still be running in the task. The activity below is newer and tells how it went.".into());
            }
        }
        Given::Excerpt(excerpt) if !excerpt.is_empty() => parts.extend([
            "<task_conversation>".into(),
            excerpt.to_string(),
            "</task_conversation>".into(),
        ]),
        Given::Excerpt(_) | Given::Earlier => {}
    }
    if !log.is_empty() {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        parts.extend([
            format!("<task_activity as_of=\"{now}\">"),
            log.to_string(),
            "</task_activity>".into(),
        ]);
    } else if matches!(given, Given::Earlier) {
        parts.push("(No new activity in the task since your last answer.)".into());
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn turn(id: &str, status: &str, items: Value) -> Value {
        json!({
            "id": id, "startedAt": 1, "status": status,
            "user": { "text": format!("依頼 {id}") }, "items": items,
        })
    }

    fn tool(status: &str, output: Option<&str>) -> Value {
        json!({ "type": "tool", "id": "c1", "name": "read", "kind": "read",
                "status": status, "input": { "file_path": "a.txt" }, "output": output })
    }

    fn told(turns: &[Value]) -> Cursor {
        Cursor::seeing(finished_ids(turns).iter().map(String::as_str))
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
        let (log, cursor) = activity(&turns, &told(&turns));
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
    fn a_whole_copy_has_seen_the_running_turn_as_it_was() {
        let turns = vec![turn("t1", "running", json!([tool("in_progress", None)]))];
        let cursor = Cursor::everything(&turns);
        assert_eq!(activity(&turns, &cursor).0, "");
        let ended = vec![turn("t1", "error", json!([tool("failed", Some("x"))]))];
        let (log, _) = activity(&ended, &cursor);
        assert_eq!(
            log,
            "Tool read (failed): {\"file_path\":\"a.txt\"}\n  result: x\n(This turn ended: error)"
        );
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
    fn a_transcript_holds_the_latest_turns_with_tools_and_results() {
        let turns = vec![
            turn(
                "t1",
                "done",
                json!([{ "type": "agent", "id": "a", "text": "古い返事" }]),
            ),
            turn(
                "t2",
                "done",
                json!([
                    { "type": "agent", "id": "b", "text": "調べました" },
                    tool("completed", Some("結果 x")),
                ]),
            ),
            turn("t3", "running", json!([tool("in_progress", None)])),
        ];
        let text = transcript(&turns, 2);
        assert!(
            text.starts_with("(Showing the last 2 of 3 turns.)"),
            "{text}"
        );
        assert!(!text.contains("古い返事"), "{text}");
        assert!(text.contains("User: 依頼 t2"), "{text}");
        assert!(text.contains("Assistant: 調べました"), "{text}");
        assert!(text.contains("Tool read (completed)"), "{text}");
        assert!(text.contains("  result: 結果 x"), "{text}");
        assert!(text.contains("(This turn ended: done)"), "{text}");
        assert!(
            text.contains("(This turn ended: done)\n\nUser: 依頼 t3"),
            "{text}"
        );
        assert!(!text.contains("User: 依頼 t1"), "{text}");
        assert_eq!(transcript(&[], 5), "(No turns in this conversation yet.)");
    }

    #[test]
    fn a_long_transcript_keeps_its_end() {
        let turns: Vec<Value> = (0..10)
            .map(|index| {
                turn(
                    &format!("t{index}"),
                    "done",
                    json!([{ "type": "agent", "id": format!("a{index}"), "text": "あ".repeat(4000) }]),
                )
            })
            .collect();
        let kept = transcript(&turns, 10);
        assert!(kept.starts_with("("), "{kept}");
        assert!(
            kept.contains("earlier characters of conversation left out"),
            "{kept}"
        );
        assert!(
            kept.chars().count() < TRANSCRIPT_BUDGET + 200,
            "{}",
            kept.chars().count()
        );
        assert!(kept.contains("依頼 t9"), "the newest turn stays");
    }

    #[test]
    fn only_the_first_question_carries_the_conversation() {
        let first = context("題", true, "", Given::Excerpt("User: x"));
        assert!(first.contains("while it is still working"));
        assert!(first.contains("<task_conversation>\nUser: x\n</task_conversation>"));
        assert!(!first.contains("No new activity"));
        let copy = context(
            "題",
            true,
            "",
            Given::Copy {
                while_working: true,
            },
        );
        assert!(copy.contains("a copy of that task's conversation."));
        assert!(copy.ends_with("tells how it went."), "{copy}");
        let finished = context(
            "題",
            false,
            "",
            Given::Copy {
                while_working: false,
            },
        );
        assert!(finished.ends_with("a copy of that task's conversation."));
        let later = context("題", false, "", Given::Earlier);
        assert!(later.ends_with("(No new activity in the task since your last answer.)"));
    }
}
