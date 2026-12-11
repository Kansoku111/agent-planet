//! 「セッションのデータ」, the panel the 「開く」 menu opens beside a task: the skills it loaded
//! and how often its conversation was compacted, from its saved turns
//! (docs/spec/features.md 2.4). Names and counts only: no tool input or output, no summary.

use std::collections::HashSet;

use ad_builtin_mcp::history::{TaskKind, TurnRecord};
use serde_json::{Value, json};

use crate::skills::mentioned;

/// The kind of task the window names (`thread`, `terminal`, `codex`, `agy`).
pub fn task_kind(kind: &str) -> Option<TaskKind> {
    match kind {
        "thread" => Some(TaskKind::Rpi),
        "terminal" => Some(TaskKind::Cl),
        "codex" => Some(TaskKind::Gp),
        "agy" => Some(TaskKind::Ag),
        _ => None,
    }
}

/// A turn as the panel names it: its number from 1, and its ID where the window can find it.
fn turn_ref(index: usize, turn: &TurnRecord) -> Value {
    json!({ "n": index + 1, "id": turn.id })
}

struct Used {
    name: String,
    /// Only ever read as a file (GP, AG): what the agent did with it is a guess.
    read: bool,
    turns: Vec<Value>,
}

/// `known`: the skills of the task's folder. A `/name` (GP: `$name`) in the user's words or a
/// `SKILL.md` read counts only for those, as in the improvement of skills (skills/improve):
/// elsewhere they are paths and ordinary work on a file. A skill tool's call always counts.
pub fn summarize(kind: TaskKind, turns: &[TurnRecord], known: &HashSet<&str>) -> Value {
    let sigil = if kind == TaskKind::Gp { '$' } else { '/' };
    let mut skills: Vec<Used> = Vec::new();
    let mut compactions = 0;
    let mut compacted = Vec::new();
    for (index, turn) in turns.iter().enumerate() {
        let mut loaded: Vec<&str> = turn
            .loaded
            .iter()
            .map(String::as_str)
            .filter(|name| !name.is_empty())
            .collect();
        for text in std::iter::once(&turn.request).chain(&turn.steers) {
            for name in mentioned(text, sigil) {
                if known.contains(name) && !loaded.contains(&name) {
                    loaded.push(name);
                }
            }
        }
        // Codex and Antigravity load a skill by reading its file.
        let read: Vec<&str> = match kind {
            TaskKind::Gp | TaskKind::Ag => turn
                .read
                .iter()
                .map(String::as_str)
                .filter(|name| known.contains(name) && !loaded.contains(name))
                .collect(),
            _ => Vec::new(),
        };
        let found = loaded.iter().map(|name| (*name, false));
        for (name, by_reading) in found.chain(read.iter().map(|name| (*name, true))) {
            match skills.iter_mut().find(|skill| skill.name == name) {
                Some(skill) => {
                    skill.read &= by_reading;
                    skill.turns.push(turn_ref(index, turn));
                }
                None => skills.push(Used {
                    name: name.to_string(),
                    read: by_reading,
                    turns: vec![turn_ref(index, turn)],
                }),
            }
        }
        if turn.compactions > 0 {
            compactions += turn.compactions;
            compacted.push(turn_ref(index, turn));
        }
    }
    let skills: Vec<Value> = skills
        .into_iter()
        .map(|skill| json!({ "name": skill.name, "read": skill.read, "turns": skill.turns }))
        .collect();
    json!({
        "turns": turns.len(),
        "skills": skills,
        // Antigravity does not say when it compacts.
        "compactions": (kind != TaskKind::Ag)
            .then(|| json!({ "count": compactions, "turns": compacted })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(id: &str, request: &str) -> TurnRecord {
        TurnRecord {
            id: Some(id.into()),
            request: request.into(),
            ..TurnRecord::default()
        }
    }

    #[test]
    fn skills_are_listed_once_with_the_turns_that_loaded_them() {
        let mut first = turn("a", "/kfix 直して /tmp も見て");
        first.loaded = vec!["yomiyasu".into()];
        let mut second = turn("b", "続き");
        second.loaded = vec!["kfix".into()];
        second.compactions = 2;
        let known = HashSet::from(["kfix", "yomiyasu"]);
        let data = summarize(TaskKind::Rpi, &[first, second], &known);
        assert_eq!(data["turns"], 2);
        assert_eq!(
            data["skills"],
            json!([
                { "name": "yomiyasu", "read": false, "turns": [{ "n": 1, "id": "a" }] },
                { "name": "kfix", "read": false,
                  "turns": [{ "n": 1, "id": "a" }, { "n": 2, "id": "b" }] },
            ])
        );
        assert_eq!(
            data["compactions"],
            json!({ "count": 2, "turns": [{ "n": 2, "id": "b" }] })
        );
    }

    #[test]
    fn codex_reads_skills_and_names_them_with_a_dollar() {
        let mut first = turn("a", "$hodomia で解析");
        first.read = vec!["hodomia".into(), "forma".into(), "unknown".into()];
        let mut second = turn("b", "/kfix");
        second.read = vec!["forma".into()];
        let known = HashSet::from(["hodomia", "forma", "kfix"]);
        let data = summarize(TaskKind::Gp, &[first, second], &known);
        assert_eq!(
            data["skills"],
            json!([
                { "name": "hodomia", "read": false, "turns": [{ "n": 1, "id": "a" }] },
                { "name": "forma", "read": true,
                  "turns": [{ "n": 1, "id": "a" }, { "n": 2, "id": "b" }] },
            ])
        );
        assert_eq!(data["compactions"]["count"], 0);
    }

    #[test]
    fn rpi_and_claude_code_reading_a_skill_file_is_not_a_load_and_antigravity_has_no_count() {
        let mut first = turn("a", "見て");
        first.read = vec!["kfix".into()];
        let known = HashSet::from(["kfix"]);
        let data = summarize(TaskKind::Cl, std::slice::from_ref(&first), &known);
        assert_eq!(data["skills"], json!([]));
        let data = summarize(TaskKind::Ag, &[first], &known);
        assert_eq!(data["skills"][0]["read"], true);
        assert_eq!(data["compactions"], Value::Null);
    }
}
