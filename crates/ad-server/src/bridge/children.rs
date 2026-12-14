//! Running one bridged child: Claude Code or Antigravity's `agy` without a terminal, a Codex task
//! of its own, or one run of the app's own agent. Each shows in the panel while it works and leaves nothing
//! behind.

use std::sync::Arc;
use std::time::Duration;

use ad_claude::agy;
use ad_claude::headless::{Cli, Extras, NewSession, worker_args};
use ad_codex::NewTask;
use ad_core::{CancellationToken, PermissionMode};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::panel::{items_of, usage_of};
use super::route::{Child, Target};
use super::{Bridge, Parent};
use crate::tasks::model::mode_name;
use crate::tasks::one_shot::OneShot;

/// The panel gets at most one frame per child in this long.
const PUBLISH_AFTER: Duration = Duration::from_millis(150);
/// How long a stopped child may take to end.
const STOP_WAIT: Duration = Duration::from_secs(20);

const STOPPED: &str = "The subagent was stopped.";
const NO_TEXT: &str = "(the subagent returned no text)";
/// Claude Code has no sandbox here, so a child is full access or read-only; a task between
/// the two gets neither.
const NOT_UNSANDBOXED: &str = "This task may only write in its working folder, so a Claude Code subagent (which runs unsandboxed) is not allowed. Give the task full access or choose another kind in the settings.";
/// AGY has no sandbox that keeps its writes in the folder either.
const AGY_NOT_UNSANDBOXED: &str = "This task may only write in its working folder, so an Antigravity subagent (which runs unsandboxed) is not allowed. Give the task full access or choose another kind in the settings.";

/// What a child's runtime reports.
#[derive(Debug)]
pub enum ChildEvent {
    /// Its turn changed.
    Turn(Value),
    Ended {
        /// `done`, `cancelled`, `stopped` or `error`.
        status: String,
        text: String,
        error: Option<String>,
    },
}

/// A child with a session of its own in a runtime.
enum Session {
    Claude(String),
    Codex(String),
}

impl Bridge {
    /// Runs the child and returns its answer, or why there is none. `note` is the standing
    /// note it starts with.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_child(
        self: &Arc<Self>,
        parent: &Parent,
        target: &Target,
        child: &Child,
        view: &str,
        prompt: &str,
        note: &str,
        stop: CancellationToken,
    ) -> Result<String, String> {
        if stop.is_cancelled() {
            return Err(STOPPED.into());
        }
        match target {
            Target::Ordinary { model_value, .. } => {
                self.run_ordinary(parent, model_value, child, view, prompt, note, stop)
                    .await
            }
            Target::Claude { model, .. } => {
                self.run_claude(parent, model, child, view, prompt, note, stop)
                    .await
            }
            Target::Codex { .. } => {
                self.run_codex(parent, child, view, prompt, note, stop)
                    .await
            }
            Target::Agy { model } => self.run_agy(parent, model, view, prompt, note, stop).await,
        }
    }

    /// Antigravity's `agy` on the user's own plan, as one session that is removed at the end.
    async fn run_agy(
        self: &Arc<Self>,
        parent: &Parent,
        model: &str,
        view: &str,
        prompt: &str,
        note: &str,
        stop: CancellationToken,
    ) -> Result<String, String> {
        if parent.mode == PermissionMode::WorkspaceWrite {
            return Err(AGY_NOT_UNSANDBOXED.into());
        }
        if let Some(why) = self.agy.unusable(model) {
            return Err(why);
        }
        let writable = parent.mode == PermissionMode::FullAccess;
        if !writable {
            let why = tokio::select! {
                biased;
                () = stop.cancelled() => return Err(STOPPED.into()),
                why = self.agy.read_only_refusal() => why,
            };
            if let Some(why) = why {
                return Err(why);
            }
        }
        let custom = self.backend.settings.get().agy_instructions(Some(model));
        let parts = [agy::HEADLESS_NOTE, note, custom.as_str()];
        let instructions: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();
        let session = self.claude.create(NewSession {
            cli: Cli::Agy,
            workspace: parent.workspace.to_string_lossy().into_owned(),
            model: Some(model.to_string()),
            args: agy::worker_args(writable),
            instructions: instructions.join("\n\n"),
            ..NewSession::default()
        });
        let events = self.watch(&session.id);
        let answer = match self.claude.run(&session.id, prompt, Extras::default()) {
            Ok(_) => {
                let running = Session::Claude(session.id.clone());
                self.follow(parent, view, &running, events, stop).await
            }
            Err(error) => Err(format!("{error:#}")),
        };
        self.unwatch(&session.id);
        self.claude.remove(&session.id);
        answer
    }

    /// One run of the app's own agent. Its panel shows the answer once it has one, as the old
    /// app's headless dsh did.
    #[allow(clippy::too_many_arguments)]
    async fn run_ordinary(
        self: &Arc<Self>,
        parent: &Parent,
        model_value: &str,
        child: &Child,
        view: &str,
        prompt: &str,
        note: &str,
        stop: CancellationToken,
    ) -> Result<String, String> {
        let tasks = self
            .tasks
            .upgrade()
            .ok_or_else(|| "アプリを終了しています".to_string())?;
        let request = OneShot {
            workspace: parent.workspace.clone(),
            mode: parent.mode,
            model_value: model_value.to_string(),
            effort: child.effort.clone(),
            note: note.to_string(),
            prompt: prompt.to_string(),
        };
        let (bridge, task, id) = (self.clone(), parent.id.clone(), view.to_string());
        let text = tasks
            .run_once(request, stop, move |usage| {
                let usage = json!(usage);
                bridge.panel.change(&task, &id, |view| view.usage = usage);
            })
            .await
            .map_err(|error| format!("{error:#}"))?;
        self.panel.change(&parent.id, view, |view| {
            view.items = vec![json!({ "type": "agent", "id": "answer", "text": text })];
        });
        Ok(text)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_claude(
        self: &Arc<Self>,
        parent: &Parent,
        model: &str,
        child: &Child,
        view: &str,
        prompt: &str,
        note: &str,
        stop: CancellationToken,
    ) -> Result<String, String> {
        if parent.mode == PermissionMode::WorkspaceWrite {
            return Err(NOT_UNSANDBOXED.into());
        }
        let instructions = self
            .backend
            .settings
            .get()
            .custom_instructions(true, Some(model));
        let session = self.claude.create(NewSession {
            workspace: parent.workspace.to_string_lossy().into_owned(),
            model: Some(model.to_string()),
            effort: child.effort.clone(),
            args: worker_args(
                parent.mode == PermissionMode::FullAccess,
                &format!("{note}\n\n{instructions}"),
            ),
            ..NewSession::default()
        });
        let events = self.watch(&session.id);
        let answer = match self.claude.run(&session.id, prompt, Extras::default()) {
            Ok(_) => {
                let running = Session::Claude(session.id.clone());
                self.follow(parent, view, &running, events, stop).await
            }
            Err(error) => Err(format!("{error:#}")),
        };
        self.unwatch(&session.id);
        self.claude.remove(&session.id);
        answer
    }

    async fn run_codex(
        self: &Arc<Self>,
        parent: &Parent,
        child: &Child,
        view: &str,
        prompt: &str,
        note: &str,
        stop: CancellationToken,
    ) -> Result<String, String> {
        let runner = &self.gp.runner;
        let task = runner
            .create(NewTask {
                workspace: parent.workspace.to_string_lossy().into_owned(),
                model: child.model.clone(),
                effort: child.effort.clone(),
                permission_mode: Some(mode_name(parent.mode).to_string()),
                instructions: note.to_string(),
                unattended: true,
                subagent: Some(json!({ "parent": format!("{}:{}", parent.kind.key(), parent.id) })),
                ..NewTask::default()
            })
            .await
            .map_err(|error| format!("{error:#}"))?;
        let id = task["id"].as_str().unwrap_or_default().to_string();
        let events = self.watch(&id);
        let answer = if stop.is_cancelled() {
            Err(STOPPED.into())
        } else {
            match runner.run(&id, prompt, Vec::new(), "") {
                Ok(_) => {
                    let running = Session::Codex(id.clone());
                    self.follow(parent, view, &running, events, stop).await
                }
                Err(error) => Err(format!("{error:#}")),
            }
        };
        self.unwatch(&id);
        if let Err(error) = runner.remove(&id).await {
            tracing::warn!("cannot remove a Codex subagent's task: {error:#}");
        }
        answer
    }

    /// Shows the child's turn as it changes, until it ends; `stop` ends it.
    async fn follow(
        &self,
        parent: &Parent,
        view: &str,
        session: &Session,
        mut events: mpsc::UnboundedReceiver<ChildEvent>,
        stop: CancellationToken,
    ) -> Result<String, String> {
        let mut latest: Option<Value> = None;
        let mut publish_at: Option<Instant> = None;
        let mut give_up_at: Option<Instant> = None;
        let show = |turn: Value| {
            self.panel.change(&parent.id, view, |view| {
                view.items = items_of(&turn);
                view.background = turn["background"].clone();
                if turn["usage"].is_object() {
                    view.usage = usage_of(&turn["usage"]);
                }
            });
        };
        let ended = loop {
            let next = [publish_at, give_up_at].into_iter().flatten().min();
            tokio::select! {
                biased;
                _ = stop.cancelled(), if give_up_at.is_none() => {
                    give_up_at = Some(Instant::now() + STOP_WAIT);
                    self.stop_session(session).await;
                }
                event = events.recv() => match event {
                    Some(ChildEvent::Turn(turn)) => {
                        latest = Some(turn);
                        publish_at.get_or_insert_with(|| Instant::now() + PUBLISH_AFTER);
                    }
                    Some(ChildEvent::Ended { status, text, error }) => {
                        break Some((status, text, error));
                    }
                    None => break None,
                },
                _ = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {
                    let now = Instant::now();
                    if give_up_at.is_some_and(|at| at <= now) {
                        break None;
                    }
                    if publish_at.is_some_and(|at| at <= now) {
                        publish_at = None;
                        if let Some(turn) = latest.take() {
                            show(turn);
                        }
                    }
                }
            }
        };
        if let Some(turn) = latest {
            show(turn);
        }
        let Some((mut status, mut text, mut error)) = ended else {
            return Err(match stop.is_cancelled() {
                true => STOPPED.into(),
                false => "The subagent's runtime stopped before it finished.".into(),
            });
        };
        // Codex reports only how the turn ended: its words are in the turn.
        if let Session::Codex(id) = session {
            match self.gp.runner.turns(id) {
                Ok(turns) => {
                    let turn = turns.last().cloned().unwrap_or_default();
                    text = last_reply(&turn);
                    error = turn["error"]["message"].as_str().map(str::to_string);
                    show(turn);
                }
                Err(read) => {
                    status = "error".into();
                    error = Some(format!("{read:#}"));
                }
            }
        }
        match status.as_str() {
            "done" if text.is_empty() => Ok(NO_TEXT.into()),
            "done" => Ok(text),
            status => {
                Err(error.unwrap_or_else(|| format!("The subagent did not finish ({status}).")))
            }
        }
    }

    async fn stop_session(&self, session: &Session) {
        match session {
            Session::Claude(id) => {
                self.claude.stop(id);
            }
            Session::Codex(id) => {
                if let Err(error) = self.gp.runner.stop(id).await {
                    tracing::warn!("cannot stop a Codex subagent: {error:#}");
                }
            }
        }
    }
}

/// The words of a turn's last agent message.
fn last_reply(turn: &Value) -> String {
    turn["items"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .find(|item| item["type"] == "agent")
        .and_then(|item| item["text"].as_str())
        .unwrap_or_default()
        .to_string()
}
