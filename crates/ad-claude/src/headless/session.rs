//! A saved session, in the shape of the old app's files. Its past turns are kept as the JSON
//! they were saved as, so that fields this version does not use stay.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::run::CUT_OFF;
use super::{Cli, SessionSummary};
use crate::usage::Score;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct Session {
    pub id: String,
    /// Claude Code's, or AGY's conversation once it started.
    pub session_id: String,
    #[serde(skip_serializing_if = "Cli::is_claude")]
    pub cli: Cli,
    /// Sent before the first message (AGY only).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    pub workspace: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub args: Vec<String>,
    /// Claude Code has made the conversation: later runs resume it.
    pub started: bool,
    pub model_in_use: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub turns: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<Score>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fork_from: Option<String>,
    /// An answer that the app's end kept from whoever waited for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unheard: Option<Unheard>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Unheard {
    pub text: String,
    pub denials: Vec<Value>,
}

fn score_of(value: &Value) -> Option<Score> {
    serde_json::from_value(value.clone()).ok()
}

/// What a turn adds: unknown usage is never free.
fn turn_score(turn: &Value) -> Score {
    score_of(&turn["usage"]["score"]).unwrap_or(if turn["status"] == "running" {
        Score::default()
    } else {
        Score::UNKNOWN
    })
}

/// The score up to the end of `turns`.
fn score_up_to(turns: &[Value]) -> Score {
    turns.iter().fold(Score::default(), |total, turn| {
        score_of(&turn["totalScore"]).unwrap_or_else(|| total.plus(turn_score(turn)))
    })
}

impl Session {
    pub fn score_so_far(&self) -> Score {
        self.score.unwrap_or_else(|| score_up_to(&self.turns))
    }

    pub fn summary(&self, running: bool) -> SessionSummary {
        let last = self.turns.last().and_then(|turn| turn["status"].as_str());
        SessionSummary {
            id: self.id.clone(),
            workspace: self.workspace.clone(),
            session_id: self.session_id.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            model_in_use: self.model_in_use.clone(),
            state: if running { "running" } else { "idle" },
            last_status: if running {
                Some("running".to_string())
            } else {
                last.map(str::to_string)
            },
            created_at: self.created_at,
            updated_at: self.updated_at,
            score: self.score_so_far(),
            cli: self.cli,
        }
    }

    /// The flags of the next turn.
    pub fn arguments(&self) -> Vec<String> {
        if self.cli == Cli::Agy {
            return self.agy_arguments();
        }
        let mut args: Vec<&str> = if self.started {
            vec!["--resume", &self.session_id]
        } else if let Some(from) = &self.fork_from {
            vec![
                "--resume",
                from,
                "--fork-session",
                "--session-id",
                &self.session_id,
            ]
        } else {
            vec!["--session-id", &self.session_id]
        };
        args.extend([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--replay-user-messages",
            "--include-partial-messages",
            // Nobody is there to answer a permission prompt: what would ask is denied, and
            // the report says so.
            "--permission-prompts",
            "none",
        ]);
        if let Some(model) = &self.model {
            args.extend(["--model", model]);
        }
        if let Some(effort) = &self.effort {
            args.extend(["--effort", effort]);
        }
        args.extend(self.args.iter().map(String::as_str));
        args.into_iter().map(str::to_string).collect()
    }

    /// `agy` reads the message from stdin as stream-json, which also runs it headless.
    fn agy_arguments(&self) -> Vec<String> {
        let mut args = vec![
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
        ];
        if self.started {
            args.extend(["--conversation", &self.session_id]);
        }
        if let Some(model) = &self.model {
            args.extend(["--model", model]);
        }
        if let Some(effort) = &self.effort {
            args.extend(["--effort", effort]);
        }
        args.extend(self.args.iter().map(String::as_str));
        args.into_iter().map(str::to_string).collect()
    }

    /// The file's content, with a turn still running after the saved ones.
    pub fn to_file(&self, running: Option<&Value>) -> serde_json::Result<Vec<u8>> {
        let Some(running) = running else {
            return serde_json::to_vec(self);
        };
        let mut value = serde_json::to_value(self)?;
        if let Some(turns) = value["turns"].as_array_mut() {
            turns.push(running.clone());
        }
        serde_json::to_vec(&value)
    }

    /// A turn the app's end cut off.
    fn close_cut_off_turn(&mut self) {
        if self
            .turns
            .last()
            .is_none_or(|turn| turn["status"] != "running")
        {
            return;
        }
        let before = self
            .score
            .unwrap_or_else(|| score_up_to(&self.turns[..self.turns.len() - 1]));
        let at = self.updated_at;
        if let Some(Value::Object(turn)) = self.turns.last_mut() {
            let used = score_of(
                &turn
                    .get("usage")
                    .map_or(Value::Null, |u| u["score"].clone()),
            )
            .unwrap_or(Score::UNKNOWN);
            let total = before.plus(used);
            turn.insert("status".into(), "error".into());
            turn.insert("endedAt".into(), at.into());
            turn.insert("error".into(), json!({ "message": CUT_OFF }));
            turn.insert("totalScore".into(), json!(total));
            self.score = Some(total);
        }
    }
}

/// An ID that stays a file name in the folder.
fn safe(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// The sessions of a folder. A file that cannot be read is left as it is.
pub(super) fn load(dir: &Path) -> std::io::Result<HashMap<String, Session>> {
    let mut sessions = HashMap::new();
    for entry in std::fs::read_dir(dir)? {
        let file = entry?.path();
        if file.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let read = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Session>(&bytes).ok())
            // Saved under its own name: nothing else is written to.
            .filter(|session| {
                safe(&session.id)
                    && !session.session_id.is_empty()
                    && file
                        .file_stem()
                        .is_some_and(|stem| stem == session.id.as_str())
            });
        let Some(mut session) = read else {
            tracing::warn!("not a Claude Code session: {}", file.display());
            continue;
        };
        session.close_cut_off_turn();
        sessions.insert(session.id.clone(), session);
    }
    Ok(sessions)
}
