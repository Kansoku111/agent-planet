//! The saved list of Claude Code tasks. The shape follows the old app's
//! terminals.json; fields this version does not use (a team's, a usage
//! fallback's) are kept as they are.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::usage::{Score, ScoreBook, Scores};

/// One Claude Code task.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Record {
    pub id: String,
    pub workspace: String,
    pub title: String,
    /// The user named it, so Claude Code's titles are not applied.
    pub renamed: bool,
    pub session_id: String,
    pub transcript_path: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub archived: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// Chosen in Agent Planet; `None` leaves Claude Code's default.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Decided when the task is made: Claude Code resumes a Code Mode session
    /// only with Code Mode on.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub code_mode: bool,
    /// A switch's new task: hidden until the work was handed to it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub usage_fallback_pending: bool,
    /// A switch from this task is being made.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub usage_fallback_preparing: bool,
    /// The app ended while a switch was made.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub usage_fallback_interrupted: bool,
    /// The task a switch made this one from (`{kind, id, turnId}`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_fallback_from: Option<Value>,
    /// The task this one's work moved to (`{kind, id}`): this one is not started again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_to: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_fallback_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<Score>,
    #[serde(
        skip_serializing_if = "is_empty_book",
        serialize_with = "write_book",
        deserialize_with = "read_book"
    )]
    pub response_scores: ScoreBook,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn is_empty_book(book: &ScoreBook) -> bool {
    book.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
}

fn write_book<S: Serializer>(book: &ScoreBook, serializer: S) -> Result<S::Ok, S::Error> {
    book.lock()
        .unwrap_or_else(|e| e.into_inner())
        .serialize(serializer)
}

fn read_book<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ScoreBook, D::Error> {
    // Scores that cannot be read are worth less than the task itself.
    let value = Value::deserialize(deserializer)?;
    let scores: Scores = serde_json::from_value(value).unwrap_or_default();
    Ok(ScoreBook::new(scores.into()))
}

/// The model and level a new task starts with: the last ones chosen.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Defaults {
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Default)]
pub struct Saved {
    pub defaults: Defaults,
    pub terminals: Vec<Record>,
    /// Where a damaged list was moved aside.
    pub damaged: Option<PathBuf>,
}

/// Reads the list. A file that cannot be read is moved aside rather than
/// overwritten by an empty list.
pub fn load(file: &Path) -> io::Result<Saved> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Saved::default()),
        Err(error) => return Err(error),
    };
    let Ok(Value::Object(mut saved)) = serde_json::from_slice::<Value>(&bytes) else {
        let aside = file.with_extension(format!(
            "broken-{}.json",
            chrono::Utc::now().timestamp_millis()
        ));
        std::fs::rename(file, &aside)?;
        tracing::warn!(
            "the list of Claude Code tasks could not be read; kept as {}",
            aside.display()
        );
        return Ok(Saved {
            damaged: Some(aside),
            ..Saved::default()
        });
    };
    let defaults = saved
        .remove("defaults")
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    let terminals = match saved.remove("terminals") {
        Some(Value::Array(list)) => list
            .into_iter()
            .filter(|entry| entry["id"].is_string() && entry["workspace"].is_string())
            .filter_map(|entry| serde_json::from_value(entry).ok())
            .collect(),
        _ => Vec::new(),
    };
    Ok(Saved {
        defaults,
        terminals,
        damaged: None,
    })
}

/// Writes a file so that a crash leaves the old or the new one, never half.
/// Only the owner may read what is written (where the system has file modes).
pub fn write_atomic(file: &Path, content: &[u8]) -> io::Result<()> {
    let folder = file.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(folder)?;
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let temporary = folder.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut out = options.open(&temporary)?;
    out.write_all(content)?;
    out.sync_all()?;
    drop(out);
    // Windows can refuse the rename while something reads the file.
    let mut tries = 0;
    loop {
        match std::fs::rename(&temporary, file) {
            Ok(()) => return Ok(()),
            Err(error) if tries < 20 && error.kind() == io::ErrorKind::PermissionDenied => {
                tries += 1;
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                return Err(error);
            }
        }
    }
}

enum Job {
    Write(Vec<u8>),
    /// Answered with why the last write failed, if it did.
    Done(mpsc::Sender<Option<String>>),
}

/// Writes the list on a thread of its own, in order; of several waiting copies
/// only the newest is written.
pub struct Saver {
    jobs: mpsc::Sender<Job>,
}

impl Saver {
    pub fn new(file: PathBuf) -> io::Result<Saver> {
        let (jobs, waiting) = mpsc::channel::<Job>();
        thread::Builder::new()
            .name("claude-tasks-save".into())
            .spawn(move || {
                let mut failure = None;
                while let Ok(first) = waiting.recv() {
                    let mut content = None;
                    let mut done = Vec::new();
                    for job in std::iter::once(first).chain(waiting.try_iter()) {
                        match job {
                            Job::Write(bytes) => content = Some(bytes),
                            Job::Done(reply) => done.push(reply),
                        }
                    }
                    if let Some(content) = content {
                        failure = write_atomic(&file, &content).err().map(|error| {
                            tracing::warn!("cannot save the Claude Code tasks: {error}");
                            error.to_string()
                        });
                    }
                    for reply in done {
                        let _ = reply.send(failure.clone());
                    }
                }
            })?;
        Ok(Saver { jobs })
    }

    pub fn write<'a>(&self, defaults: &Defaults, records: impl Iterator<Item = &'a Record>) {
        #[derive(Serialize)]
        struct File<'a> {
            defaults: &'a Defaults,
            terminals: Vec<&'a Record>,
        }
        let file = File {
            defaults,
            terminals: records.collect(),
        };
        match serde_json::to_vec_pretty(&file) {
            Ok(bytes) => {
                let _ = self.jobs.send(Job::Write(bytes));
            }
            Err(error) => tracing::warn!("cannot save the Claude Code tasks: {error}"),
        }
    }

    /// Returns once everything handed over so far is on disk, or says why it is not.
    pub fn flush(&self) -> Result<(), String> {
        let (reply, done) = mpsc::channel();
        if self.jobs.send(Job::Done(reply)).is_err() {
            return Err("the saving thread ended".into());
        }
        match done.recv_timeout(Duration::from_secs(10)) {
            Ok(None) => Ok(()),
            Ok(Some(failure)) => Err(failure),
            Err(_) => Err("saving takes too long".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::usage::SavedScore;

    #[test]
    fn unknown_fields_and_scores_survive_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("terminals.json");
        std::fs::write(
            &file,
            json!({ "defaults": { "model": "opus", "effort": null }, "terminals": [
                { "id": "a", "workspace": "w", "title": "T", "team": { "id": "x" }, "future": 1,
                  "responseScores": { "m": { "score": { "points": 2.0, "priced": 1, "unpriced": 0 } } } },
                { "id": 3, "workspace": "w" },
                { "id": "b" },
                { "id": "c", "workspace": "w", "responseScores": 5 },
            ] })
            .to_string(),
        )
        .unwrap();
        let saved = load(&file).unwrap();
        assert_eq!(saved.defaults.model.as_deref(), Some("opus"));
        let ids: Vec<&str> = saved.terminals.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["a", "c"]);
        saved.terminals[0]
            .response_scores
            .lock()
            .unwrap()
            .insert("n".into(), SavedScore::default());
        let saver = Saver::new(file.clone()).unwrap();
        saver.write(&saved.defaults, saved.terminals.iter());
        saver.flush().unwrap();
        let written: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let first = &written["terminals"][0];
        assert_eq!(first["team"], json!({ "id": "x" }));
        assert_eq!(first["future"], 1);
        assert_eq!(first["responseScores"]["m"]["score"]["points"], 2.0);
        assert!(first["responseScores"].get("n").is_some());
        assert!(first.get("pinned").is_none());
        assert!(written["terminals"][1].get("responseScores").is_none());
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(left.len(), 1);
    }

    #[test]
    fn a_damaged_file_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("terminals.json");
        assert!(load(&file).unwrap().terminals.is_empty());
        std::fs::write(&file, "\0\0\0").unwrap();
        assert!(load(&file).unwrap().terminals.is_empty());
        assert!(!file.exists());
        let kept: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(kept[0].starts_with("terminals.broken-"), "{kept:?}");
    }
}
