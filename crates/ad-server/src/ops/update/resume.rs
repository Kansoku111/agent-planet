//! The tasks a restart cut off continue by themselves once the app is back: otherwise the
//! user writes 「続けて」 into each of them. Only after the restart button or an update, whose
//! moment the user chose; after a crash or a closed app they stay stopped, for the user to
//! look at first.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ad_claude::hooks::Activity;
use ad_claude::manager::RunState;
use serde::{Deserialize, Serialize};

use super::apply::Files;
use crate::app::App;
use crate::instance::{read_json, write_json};
use crate::tasks::model::Payload;

/// Sent as the next message. Marked as the app's own, like a team's automatic resume.
pub const TEXT: &str = "[Agent Desk] アプリの再起動で作業が中断されたため、自動で再開しました。中断したところから続けてください。";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    /// An ordinary task (Rpi).
    Thread,
    /// A Claude Code task.
    Terminal,
    Codex,
    Agy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cut {
    pub kind: Kind,
    pub id: String,
}

fn file(home: &Path) -> PathBuf {
    Files::new(home).folder.join("resume.json")
}

/// The user's own tasks in the middle of a turn. A team's, a preset's worker, a side chat and
/// a subagent are left to what started them.
pub fn working(app: &App) -> Vec<Cut> {
    let mut cut = Vec::new();
    let mut add = |kind, id: String| {
        if !app.teams.owns_task(&id) {
            cut.push(Cut { kind, id });
        }
    };
    for id in app.tasks.working() {
        add(Kind::Thread, id);
    }
    for task in app.claude.list() {
        // Idle with background commands only: its turn had ended.
        let turn = task.state == RunState::Running && task.activity != Activity::Idle;
        if turn && task.team.is_null() {
            add(Kind::Terminal, task.id);
        }
    }
    let runner = &app.gp.runner;
    for (meta, _) in runner.list() {
        let others = meta.is_team() || meta.is_subagent() || meta.is_side_chat() || meta.is_ab();
        if !others && runner.running(&meta.id) {
            add(Kind::Codex, meta.id);
        }
    }
    for (meta, _) in app.agy_tasks.list() {
        if meta.team.is_none() && app.agy_tasks.running(&meta.id) {
            add(Kind::Agy, meta.id);
        }
    }
    cut
}

/// Notes [`working`] for the next start, as the app goes down for a restart or an update.
pub fn record(app: &App) {
    let cut = working(app);
    let file = file(&app.paths.home);
    let written = match cut.is_empty() {
        true => std::fs::remove_file(&file).or_else(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(error.into()),
        }),
        false => write_json(&file, &cut),
    };
    if let Err(error) = written {
        tracing::warn!("cannot note the tasks to continue after the restart: {error:#}");
    }
}

/// What the last server noted, which only a start that followed its restart takes up. Read
/// once either way.
pub fn take(home: &Path, restarted: bool) -> Vec<Cut> {
    let file = file(home);
    let cut = read_json::<Vec<Cut>>(&file).unwrap_or_default();
    let _ = std::fs::remove_file(&file);
    if restarted { cut } else { Vec::new() }
}

/// Sends [`TEXT`] to each task, all at once: one slow start holds up no other.
pub async fn continue_all(app: Arc<App>, cut: Vec<Cut>) {
    let sends = cut.iter().map(|task| async {
        if let Err(error) = continue_one(&app, task).await {
            tracing::warn!(
                "cannot continue the {:?} task {} after the restart: {error:#}",
                task.kind,
                task.id
            );
        }
    });
    futures::future::join_all(sends).await;
}

async fn continue_one(app: &App, task: &Cut) -> anyhow::Result<()> {
    match task.kind {
        Kind::Thread => {
            let payload = Payload {
                text: TEXT.into(),
                images: Vec::new(),
            };
            let message = uuid::Uuid::new_v4().to_string();
            app.tasks.send(&task.id, payload, message).await.map(drop)
        }
        Kind::Terminal => crate::rpc::continue_terminal(app, &task.id, TEXT).await,
        Kind::Codex => crate::rpc::continue_codex(app, &task.id, TEXT).await,
        Kind::Agy => crate::rpc::continue_agy(app, &task.id, TEXT).await,
    }
}
