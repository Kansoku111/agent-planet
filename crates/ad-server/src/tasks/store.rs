//! The task files in the data folder:
//!
//! - `threads.json`: the task list and the creation receipts.
//! - `threads/<id>.json`: one conversation as the UI shows it, with the message receipts.
//! - `threads/<id>.live.json`: the running turn alone.
//! - `sessions/<sessionId>.jsonl`: the messages the model has seen, one per line, so that a
//!   task continues after a restart. Appended during a run; rewritten after a compaction.
//!
//! Every whole-file write goes through a temporary file, a flush to disk and a rename.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ad_core::Message;
use anyhow::{Context as _, bail};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::model::{
    Index, Item, LiveTurn, ToolStatus, Transcript, Turn, TurnError, TurnStatus, now_ms,
};
use super::side_chat;

pub const CUT_OFF: &str = "アプリの終了により中断されました。";

#[derive(Clone, Debug)]
pub struct Store {
    home: PathBuf,
}

/// A task or session ID as part of a file name. Only IDs this app (or the old one) made are
/// ever used; this keeps a damaged index from naming a file outside the folder.
fn safe_name(id: &str) -> anyhow::Result<&str> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok {
        bail!("不正な ID です: {id}");
    }
    Ok(id)
}

/// Writes `bytes` as `file` so that a crash leaves either the old or the new content.
pub fn write_atomic(file: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = file.parent().context("no parent folder")?;
    std::fs::create_dir_all(parent)?;
    // Unique per write: two writes of one file at once (a team child started from two
    // places) must not share a temporary, or one renames the other's half-written file.
    let temporary = file.with_file_name(format!(
        "{}.{}.tmp",
        file.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("file"),
        uuid::Uuid::new_v4().simple()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        out.write_all(bytes)?;
        out.sync_all()?;
        drop(out);
        rename(&temporary, file)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.with_context(|| format!("cannot write {}", file.display()))
}

/// Windows refuses to replace a file another program (a virus scanner, an indexer) has open for
/// a moment.
fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut wait = Duration::from_millis(10);
    for _ in 0..6 {
        match std::fs::rename(from, to) {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(wait);
                wait *= 2;
            }
            other => return other,
        }
    }
    std::fs::rename(from, to)
}

fn remove_if_present(file: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("cannot delete {}", file.display()))
        }
        _ => Ok(()),
    }
}

/// `None` when the file does not exist.
fn read_json<T: DeserializeOwned>(file: &Path) -> anyhow::Result<Option<T>> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", file.display())),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .with_context(|| format!("{} が壊れています", file.display()))
}

fn write_json<T: Serialize>(file: &Path, value: &T) -> anyhow::Result<()> {
    write_atomic(file, &serde_json::to_vec(value)?)
}

impl Store {
    pub fn new(home: &Path) -> Self {
        Store {
            home: home.to_path_buf(),
        }
    }

    fn index_path(&self) -> PathBuf {
        self.home.join("threads.json")
    }

    fn transcript_path(&self, id: &str) -> anyhow::Result<PathBuf> {
        Ok(self
            .home
            .join("threads")
            .join(format!("{}.json", safe_name(id)?)))
    }

    fn live_path(&self, id: &str) -> anyhow::Result<PathBuf> {
        Ok(self
            .home
            .join("threads")
            .join(format!("{}.live.json", safe_name(id)?)))
    }

    fn session_path(&self, session: &str) -> anyhow::Result<PathBuf> {
        Ok(self
            .home
            .join("sessions")
            .join(format!("{}.jsonl", safe_name(session)?)))
    }

    /// A damaged list is set aside (like the old app) so that the app still starts; a list from a
    /// newer format stops the start instead, so that it is never overwritten.
    /// The second value tells the user about a list that was set aside.
    pub fn load_index(&self) -> anyhow::Result<(Index, Option<String>)> {
        let path = self.index_path();
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Index::default(), None));
            }
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", path.display()));
            }
        };
        let value: serde_json::Value = match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(error) => return self.set_aside(&path, error),
        };
        if value["version"].as_u64().is_some_and(|version| version > 1) {
            bail!(
                "{} は新しい形式です。このバージョンでは開けません。",
                path.display()
            );
        }
        let mut index: Index = match serde_json::from_value(value) {
            Ok(index) => index,
            Err(error) => return self.set_aside(&path, error),
        };
        for thread in &mut index.threads {
            thread.extra.remove("status");
            thread.extra.remove("pendingApproval");
        }
        Ok((index, None))
    }

    fn set_aside(
        &self,
        path: &Path,
        error: serde_json::Error,
    ) -> anyhow::Result<(Index, Option<String>)> {
        let aside = path.with_file_name(format!("threads.json.corrupt-{}", now_ms()));
        std::fs::rename(path, &aside)
            .with_context(|| format!("cannot set aside the damaged {}", path.display()))?;
        tracing::warn!(
            "{} is damaged ({error}); kept as {}",
            path.display(),
            aside.display()
        );
        let notice = format!(
            "タスクの一覧が壊れていたため、{} に退避して空の一覧で起動しました。",
            aside.display()
        );
        Ok((Index::default(), Some(notice)))
    }

    pub fn save_index(&self, index: &Index) -> anyhow::Result<()> {
        write_json(&self.index_path(), index)
    }

    /// The conversation with the running turn merged in. A turn left running by a process that
    /// stopped is closed as cut off. A damaged file is an error: it is neither moved nor
    /// overwritten.
    pub fn load_transcript(&self, id: &str) -> anyhow::Result<Transcript> {
        let mut transcript: Transcript =
            read_json(&self.transcript_path(id)?)?.unwrap_or_else(Transcript::new);
        if transcript.version > 1 {
            bail!("この会話は新しい形式です。このバージョンでは開けません。");
        }
        if let Some(live) = read_json::<LiveTurn>(&self.live_path(id)?)?
            && live.revision == transcript.revision
        {
            match transcript
                .turns
                .iter_mut()
                .find(|turn| turn.id == live.turn.id)
            {
                Some(turn) => *turn = live.turn,
                None => transcript.turns.push(live.turn),
            }
        }
        for turn in &mut transcript.turns {
            close_cut_off(turn);
        }
        Ok(transcript)
    }

    /// Writes the whole conversation; the live file it replaces is deleted.
    pub fn save_transcript(&self, id: &str, transcript: &Transcript) -> anyhow::Result<()> {
        write_json(&self.transcript_path(id)?, transcript)?;
        // A leftover live file is ignored: its revision is older.
        if let Err(error) = remove_if_present(&self.live_path(id)?) {
            tracing::warn!("{error:#}");
        }
        Ok(())
    }

    pub fn save_live(&self, id: &str, revision: u64, turn: &Turn) -> anyhow::Result<()> {
        #[derive(Serialize)]
        struct Live<'a> {
            version: u32,
            revision: u64,
            turn: &'a Turn,
        }
        write_json(
            &self.live_path(id)?,
            &Live {
                version: 1,
                revision,
                turn,
            },
        )
    }

    /// Whether any file of the task or of the session is there. An ID that cannot name a
    /// file counts as taken.
    pub fn has_files(&self, id: &str, session: &str) -> bool {
        [
            self.transcript_path(id),
            self.live_path(id),
            self.session_path(session),
        ]
        .into_iter()
        .any(|path| path.map_or(true, |path| std::fs::symlink_metadata(path).is_ok()))
    }

    /// Deletes a task's files. The history file goes with it.
    pub fn delete(&self, id: &str, session: Option<&str>) -> anyhow::Result<()> {
        remove_if_present(&self.live_path(id)?)?;
        remove_if_present(&self.transcript_path(id)?)?;
        if let Some(session) = session {
            self.delete_session(session)?;
        }
        Ok(())
    }

    pub fn delete_session(&self, session: &str) -> anyhow::Result<()> {
        remove_if_present(&self.session_path(session)?)
    }

    pub fn delete_file(&self, file: &Path) -> anyhow::Result<()> {
        remove_if_present(file)
    }

    /// `subagents/<threadId>.json` (see `subagents::record`).
    /// `side-chats.json`. A damaged file is set aside (the second value), so that it is not
    /// overwritten.
    pub fn load_side_chats(&self) -> anyhow::Result<(side_chat::File, bool)> {
        let path = self.home.join("side-chats.json");
        match read_json::<side_chat::File>(&path) {
            Ok(file) => Ok((file.unwrap_or_default(), false)),
            Err(error) => {
                let aside = path.with_file_name(format!("side-chats.json.corrupt-{}", now_ms()));
                std::fs::rename(&path, &aside)
                    .with_context(|| format!("cannot set aside the damaged {}", path.display()))?;
                tracing::warn!("{error:#}; kept as {}", aside.display());
                Ok((side_chat::File::default(), true))
            }
        }
    }

    pub fn save_side_chats(&self, file: &side_chat::File) -> anyhow::Result<()> {
        write_json(&self.home.join("side-chats.json"), file)
    }

    pub fn subagents_path(&self, id: &str) -> anyhow::Result<PathBuf> {
        Ok(self
            .home
            .join("subagents")
            .join(format!("{}.json", safe_name(id)?)))
    }

    /// The saved model history; `None` when there is none. A last line cut off by a crash is
    /// dropped (and the file repaired); damage anywhere else is an error.
    pub fn load_session(&self, session: &str) -> anyhow::Result<Option<Vec<Message>>> {
        let path = self.session_path(session)?;
        let text = match std::fs::read(&path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", path.display()));
            }
        };
        let complete = text.is_empty() || text.ends_with('\n');
        let lines: Vec<&str> = text.lines().filter(|line| !line.is_empty()).collect();
        let mut messages = Vec::with_capacity(lines.len());
        let mut repair = !complete;
        for (at, line) in lines.iter().enumerate() {
            match serde_json::from_str::<Message>(line) {
                Ok(message) => messages.push(message),
                Err(_) if !complete && at + 1 == lines.len() => repair = true,
                Err(error) => bail!(
                    "{} の {} 行目が壊れています: {error}",
                    path.display(),
                    at + 1
                ),
            }
        }
        if repair {
            self.rewrite_session(session, &messages)?;
        }
        Ok(Some(messages))
    }

    pub fn append_session(&self, session: &str, message: &Message) -> anyhow::Result<()> {
        let path = self.session_path(session)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        file.write_all(&line)
            .and_then(|()| file.sync_data())
            .with_context(|| format!("cannot write {}", path.display()))
    }

    pub fn rewrite_session(&self, session: &str, messages: &[Message]) -> anyhow::Result<()> {
        let mut bytes = Vec::new();
        for message in messages {
            serde_json::to_writer(&mut bytes, message)?;
            bytes.push(b'\n');
        }
        write_atomic(&self.session_path(session)?, &bytes)
    }
}

/// The end of the last thing that happened in a turn.
fn last_activity(turn: &Turn) -> u64 {
    turn.items
        .iter()
        .map(|item| match item {
            Item::Tool(tool) => tool.ended_at.or(tool.started_at).unwrap_or(0),
            Item::Steer(steer) => steer.at,
            _ => 0,
        })
        .fold(turn.started_at, u64::max)
}

fn close_cut_off(turn: &mut Turn) {
    if turn.status != TurnStatus::Running {
        return;
    }
    let ended = last_activity(turn);
    turn.status = TurnStatus::Error;
    turn.ended_at = Some(ended);
    turn.drop_unsettled_speed();
    turn.error = Some(TurnError {
        message: CUT_OFF.into(),
        detail: None,
    });
    for item in &mut turn.items {
        if let Item::Tool(tool) = item {
            if matches!(tool.status, ToolStatus::Pending | ToolStatus::InProgress) {
                tool.status = ToolStatus::Failed;
                tool.ended_at = Some(ended);
            }
            tool.permission = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ad_core::{ContentBlock, UserMessage};

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ad-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn user(text: &str) -> Message {
        Message::User(UserMessage {
            content: vec![ContentBlock::text(text)],
            timestamp: Default::default(),
        })
    }

    #[test]
    fn writes_of_one_file_at_once_all_land_whole() {
        let home = folder("atomic");
        let file = home.join("child.md");
        let writers: Vec<_> = (0..8)
            .map(|writer| {
                let file = file.clone();
                std::thread::spawn(move || {
                    let text = format!("writer {writer} ").repeat(2000);
                    for _ in 0..20 {
                        write_atomic(&file, text.as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let text = std::fs::read_to_string(&file).unwrap();
        let first = text.split(' ').take(2).collect::<Vec<_>>().join(" ");
        assert_eq!(text, format!("{first} ").repeat(2000));
        let left: Vec<_> = std::fs::read_dir(&home).unwrap().collect();
        assert_eq!(left.len(), 1, "no temporary file is left");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_cut_off_history_line_is_dropped_and_repaired() {
        let home = folder("session");
        let store = Store::new(&home);
        assert!(store.load_session("s1").unwrap().is_none());
        store.append_session("s1", &user("one")).unwrap();
        store.append_session("s1", &user("two")).unwrap();
        let path = home.join("sessions").join("s1.jsonl");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"{\"role\":\"user\",\"con");
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(store.load_session("s1").unwrap().unwrap().len(), 2);
        store.append_session("s1", &user("three")).unwrap();
        assert_eq!(store.load_session("s1").unwrap().unwrap().len(), 3);
        // Damage before the end is not repaired by dropping messages.
        std::fs::write(&path, "garbage\n{}\n").unwrap();
        assert!(store.load_session("s1").is_err());
        assert!(store.load_session("../x").is_err());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_live_turn_counts_only_for_its_revision_and_is_closed_after_a_crash() {
        let home = folder("live");
        let store = Store::new(&home);
        let turn: Turn = serde_json::from_value(serde_json::json!({
            "id": "turn-1", "startedAt": 10, "status": "running",
            "user": { "text": "hi" },
            "items": [{ "type": "tool", "id": "c", "name": "pwsh", "kind": "execute",
                        "status": "pending", "startedAt": 20,
                        "permission": { "requestId": "r", "options": [] } }],
        }))
        .unwrap();
        let mut transcript = Transcript::new();
        transcript.revision = 3;
        store.save_transcript("t", &transcript).unwrap();
        store.save_live("t", 2, &turn).unwrap();
        assert!(store.load_transcript("t").unwrap().turns.is_empty());
        store.save_live("t", 3, &turn).unwrap();
        let loaded = store.load_transcript("t").unwrap();
        assert_eq!(loaded.turns[0].status, TurnStatus::Error);
        assert_eq!(loaded.turns[0].ended_at, Some(20));
        let Item::Tool(tool) = &loaded.turns[0].items[0] else {
            panic!("not a tool")
        };
        assert_eq!(tool.status, ToolStatus::Failed);
        assert!(tool.permission.is_none());
        store.save_transcript("t", &loaded).unwrap();
        assert!(!home.join("threads").join("t.live.json").exists());
        std::fs::remove_dir_all(home).unwrap();
    }
}
