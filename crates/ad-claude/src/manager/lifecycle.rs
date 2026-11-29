//! Creating a task, starting Claude Code (again), changing its model, and
//! ending or deleting it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{anyhow, bail};
use serde_json::{Value, json};

use super::{Event, Lease, Live, Manager, State, Summary, io, not_found, now_ms};
use crate::hook_client::{HOOK_URL_ENV, ID_ENV, SECRET_ENV, SUBAGENT_EFFORT_ENV};
use crate::hooks::{self, Activity, Background, HookOptions};
use crate::launch::{self, CODE_MODE_ENV, SUBAGENT_MODEL_ENV, SUBAGENT_MODEL_FORCE_ENV};
use crate::pty::PtyCommand;
use crate::screen::{Mirror, Size};
use crate::store::{Record, write_atomic};

const SETTINGS_FILE: &str = "claude-terminal-settings.json";
const INSTRUCTIONS_FILE: &str = "claude-instructions.md";
const TASK_MCP_FOLDER: &str = "claude-task-mcp";

/// A new random ID or secret.
fn random_hex(bytes: usize) -> anyhow::Result<String> {
    let mut random = vec![0u8; bytes];
    getrandom::fill(&mut random).map_err(|error| anyhow!("no random numbers: {error}"))?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn check_choice(model: Option<&str>, effort: Option<&str>) -> anyhow::Result<()> {
    if model.is_some_and(|model| !launch::valid_model(model)) {
        bail!("このモデルは指定できません");
    }
    if effort.is_some_and(|effort| !crate::EFFORTS.contains(&effort)) {
        bail!("この推論レベルは指定できません");
    }
    Ok(())
}

/// A task to make. `model` and `effort`: `None` takes the last ones chosen,
/// `Some(None)` Claude Code's own default.
#[derive(Debug, Default)]
pub struct NewTask {
    pub workspace: String,
    pub size: Option<Size>,
    pub model: Option<Option<String>>,
    pub effort: Option<Option<String>>,
    /// Set for a switch's new task.
    pub switch: Option<SwitchTarget>,
}

/// The task a switch makes: hidden until [`Manager::reveal`].
#[derive(Debug)]
pub struct SwitchTarget {
    pub title: String,
    /// What it was made from (`{kind, id, turnId}`).
    pub from: Value,
}

/// A size for a terminal nobody has shown yet.
const FIRST_SIZE: Size = Size {
    cols: 100,
    rows: 30,
};

impl Manager {
    /// Starts Claude Code in a folder as a new task.
    pub fn create(&self, task: NewTask) -> anyhow::Result<Summary> {
        let workspace = Path::new(&task.workspace);
        if !workspace.is_absolute() || !workspace.is_dir() {
            bail!("フォルダが見つかりません: {}", task.workspace);
        }
        check_choice(
            task.model.as_ref().and_then(Option::as_deref),
            task.effort.as_ref().and_then(Option::as_deref),
        )?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_ms();
        let mut state = self.state();
        if state.closing {
            bail!("アプリを終了しています");
        }
        let code_mode = self.options().host.settings().code_mode && self.code_mode_consented();
        let (title, from) = match task.switch {
            Some(switch) => (launch::user_title(&switch.title), Some(switch.from)),
            None => (None, None),
        };
        let record = Record {
            id: id.clone(),
            workspace: task.workspace.clone(),
            renamed: title.is_some(),
            title: title.unwrap_or_else(|| launch::DEFAULT_TITLE.to_string()),
            usage_fallback_pending: from.is_some(),
            usage_fallback_from: from,
            session_id: uuid::Uuid::new_v4().to_string(),
            created_at: now,
            updated_at: now,
            model: task.model.unwrap_or_else(|| state.defaults.model.clone()),
            effort: task.effort.unwrap_or_else(|| state.defaults.effort.clone()),
            code_mode,
            ..Record::default()
        };
        state.records.push(record);
        if let Err(error) = self.start(&mut state, &id, task.size.unwrap_or(FIRST_SIZE), None) {
            state.records.retain(|record| record.id != id);
            return Err(error);
        }
        self.save(&state);
        self.changed(&state, &id);
        let record = state.record(&id).ok_or_else(not_found)?;
        Ok(self.summary_of(&state, record))
    }

    /// Writes the MCP servers of one start of a task, if it gets any.
    fn task_mcp_file(&self, record: &Record) -> anyhow::Result<(Option<PathBuf>, Option<Lease>)> {
        let host = &self.options().host;
        let given = host.task_mcp(&record.id, Path::new(&record.workspace));
        if given.servers.is_empty() {
            return Ok((None, given.lease));
        }
        let file = self.mcp_file_of(&record.id);
        let content = serde_json::to_vec_pretty(&json!({ "mcpServers": given.servers }))?;
        write_atomic(&file, &content)?;
        Ok((Some(file), given.lease))
    }

    /// The file can hold tokens, so it stays no longer than the process it was written for.
    pub(super) fn delete_mcp_file(&self, id: &str) {
        if let Err(error) = std::fs::remove_file(self.mcp_file_of(id))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("cannot delete the MCP settings of {id}: {error}");
        }
    }

    fn mcp_file_of(&self, id: &str) -> PathBuf {
        self.options()
            .data_dir
            .join(TASK_MCP_FOLDER)
            .join(format!("{id}.json"))
    }

    /// Starts Claude Code for a task, resuming its session when there is one.
    /// `prompt`: a first message it starts working on.
    ///
    /// The lock stays held: the spawner never calls the sink from inside
    /// `spawn`, and the output waits until the process is recorded.
    pub(super) fn start(
        &self,
        state: &mut State,
        id: &str,
        size: Size,
        prompt: Option<&str>,
    ) -> anyhow::Result<()> {
        let options = self.options();
        let record = state.record(id).ok_or_else(not_found)?.clone();
        let mut env = (options.environment)();
        let Some(claude) = (options.find_claude)(&env) else {
            bail!(
                "Claude Code（claude コマンド）が見つかりません。Claude Code をインストールしてから開き直してください。"
            );
        };
        if !Path::new(&record.workspace).is_dir() {
            bail!("作業フォルダが見つかりません: {}", record.workspace);
        }
        let resume = self
            .transcript_file(record.transcript_path.as_deref(), &record.session_id)
            .is_some();
        let settings = options.host.settings();
        // Written at each start, so a resume takes what the settings say now.
        let standing = launch::instructions_section(&settings.instructions);
        let instructions_file = options.data_dir.join(INSTRUCTIONS_FILE);
        if !standing.is_empty() {
            write_atomic(&instructions_file, standing.as_bytes())?;
        }
        // The user's agents can change between starts.
        let denied = launch::unrouted_agents(&options.claude_home, &env);
        let subagents = settings.subagents;
        let hook_settings = hooks::settings(
            &options.hook_program,
            &HookOptions {
                denied_agents: &denied,
                subagent_effort: subagents.effort.is_some(),
                team_leader: false,
            },
        );
        let settings_file = options.data_dir.join(SETTINGS_FILE);
        write_atomic(&settings_file, &serde_json::to_vec_pretty(&hook_settings)?)?;
        let (task_mcp, lease) = self.task_mcp_file(&record)?;

        let text = |path: &Path| path.to_string_lossy().into_owned();
        let session = if resume { "--resume" } else { "--session-id" };
        let mut args = vec![session.to_string(), record.session_id.clone()];
        // These apply to this session only; a `/model` typed in Claude Code
        // would change the user's default everywhere.
        if let Some(model) = &record.model {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(effort) = &record.effort {
            args.extend(["--effort".into(), effort.clone()]);
        }
        if !standing.is_empty() {
            args.extend([
                "--append-system-prompt-file".into(),
                text(&instructions_file),
            ]);
        }
        // Some flags take a list (--mcp-config, --disallowedTools), so the
        // single-value --settings comes last: a prompt after it stays one.
        if let Some(file) = &task_mcp {
            args.extend(["--mcp-config".into(), text(file)]);
        }
        if subagents.native_off {
            args.extend(["--disallowedTools".into(), "Agent,Task".into()]);
        }
        args.extend(["--settings".into(), text(&settings_file)]);
        args.extend(prompt.map(str::to_string));
        let command = launch::command_for(&claude, args, &env, &|file| file.is_file())
            .map_err(|error| anyhow!("Claude Code を起動できませんでした: {error}"))?;

        let secret = random_hex(18)?;
        env.remove_session_markers();
        if record.code_mode {
            env.set(CODE_MODE_ENV, "1");
        }
        env.set_terminal();
        env.set(HOOK_URL_ENV, options.host.hook_url());
        env.set(ID_ENV, record.id.clone());
        env.set(SECRET_ENV, secret.clone());
        if let Some(model) = subagents.model {
            env.set(SUBAGENT_MODEL_ENV, model);
            env.set(SUBAGENT_MODEL_FORCE_ENV, "1");
        }
        if let Some(effort) = subagents.effort {
            env.set(SUBAGENT_EFFORT_ENV, effort);
        }

        state.generations += 1;
        let generation = state.generations;
        let sink = io::Sink {
            manager: self.weak(),
            id: id.to_string(),
            generation,
        };
        let process = options
            .spawner
            .spawn(
                PtyCommand {
                    program: command.program,
                    args: command.args,
                    cwd: PathBuf::from(&record.workspace),
                    env: env.into_entries(),
                    cols: size.cols,
                    rows: size.rows,
                },
                Box::new(sink),
            )
            .map_err(|error| {
                self.delete_mcp_file(id);
                anyhow!("Claude Code を起動できませんでした: {error}")
            })?;
        let started_ms = now_ms();
        state.live.insert(
            id.to_string(),
            Live {
                generation,
                process,
                screen: Mirror::new(size),
                decoder: io::Utf8Stream::default(),
                secret,
                size,
                alive: true,
                activity: if prompt.is_some() {
                    Activity::Running
                } else {
                    Activity::Idle
                },
                exit_code: None,
                controller: None,
                sizes: HashMap::new(),
                model: record.model.clone(),
                effort: record.effort.clone(),
                background: Background::default(),
                started: Instant::now(),
                started_ms,
                session: None,
                input_ms: 0,
                running_ms: if prompt.is_some() { started_ms } else { 0 },
                send_blocked: false,
                prompt_pending: prompt.is_some(),
                trust_required: false,
                question: None,
                usage_turn: None,
                dialog_revision: 0,
                stop_requested: false,
                replacing: false,
                redraw: 0,
                exited: tokio::sync::watch::Sender::new(false),
                messages: None,
                lease,
            },
        );
        if prompt.is_some() {
            self.limit_prompt_start(id, generation);
        }
        let how = if resume { "resumed" } else { "started" };
        tracing::info!("claude {how} in {} ({id})", record.workspace);
        Ok(())
    }

    /// Starts Claude Code again after it ended, resuming its conversation.
    /// `prompt` is sent as it starts.
    pub fn restart(
        &self,
        id: &str,
        viewer: Option<u64>,
        size: Option<Size>,
        prompt: Option<&str>,
    ) -> anyhow::Result<Summary> {
        let mut state = self.state();
        state.record(id).ok_or_else(not_found)?;
        state.refuse_handed_over(id)?;
        state.call_off_switch(id);
        if state.closing {
            bail!("アプリを終了しています");
        }
        let running = state
            .live
            .get(id)
            .is_some_and(|live| live.alive && !live.replacing);
        if !running {
            state.broadcast(id, &json!({ "event": "termReset", "terminalId": id }));
            let size = size
                .or_else(|| state.live.get(id).map(|live| live.size))
                .unwrap_or(FIRST_SIZE);
            self.start(&mut state, id, size, prompt)?;
            if let (Some(viewer), Some(live)) = (viewer, state.live.get_mut(id)) {
                live.sizes.insert(viewer, size);
            }
            self.changed(&state, id);
        }
        let record = state.record(id).ok_or_else(not_found)?;
        Ok(self.summary_of(&state, record))
    }

    /// Changes the model or reasoning level (`None` keeps it, `Some(None)` is
    /// Claude Code's default). Claude Code takes them only at start, so an
    /// idle one is started again on the same conversation; a working one is left
    /// alone.
    pub async fn configure(
        &self,
        id: &str,
        viewer: Option<u64>,
        model: Option<Option<String>>,
        effort: Option<Option<String>>,
    ) -> anyhow::Result<Summary> {
        let (generation, size, mut exited) = {
            let mut state = self.state();
            state.refuse_handed_over(id)?;
            state.call_off_switch(id);
            let record = state.record(id).ok_or_else(not_found)?;
            let model = model.unwrap_or_else(|| record.model.clone());
            let effort = effort.unwrap_or_else(|| record.effort.clone());
            check_choice(model.as_deref(), effort.as_deref())?;
            if let Some(live) = state.live.get(id).filter(|live| live.alive) {
                if live.activity != Activity::Idle {
                    bail!("Claude Code が作業中です。終わってから変更してください");
                }
                // Starting it again ends the agents it runs in the background.
                if live.background.len(Instant::now()) > 0 {
                    bail!(
                        "Claude Code の裏でサブエージェントなどが動いています。終わってから変更してください"
                    );
                }
            }
            if let Some(record) = state.record_mut(id) {
                record.model = model.clone();
                record.effort = effort.clone();
            }
            state.defaults.model = model;
            state.defaults.effort = effort;
            self.save(&state);
            match state.live.get_mut(id).filter(|live| live.alive) {
                Some(live) => {
                    tracing::info!(
                        "terminal {id}: ending Claude Code to start it again with a new model or level"
                    );
                    live.replacing = true;
                    let exited = live.exited.subscribe();
                    live.process.kill();
                    (live.generation, live.size, exited)
                }
                None => {
                    self.changed(&state, id);
                    let record = state.record(id).ok_or_else(not_found)?;
                    return Ok(self.summary_of(&state, record));
                }
            }
        };
        let _ =
            tokio::time::timeout(self.timing().exit_wait, exited.wait_for(|exited| *exited)).await;
        {
            let mut state = self.state();
            let current = state.live_mut(id, generation).map(|live| {
                let stays = live.alive || live.stop_requested;
                if stays {
                    live.replacing = false;
                }
                (live.alive, stays)
            });
            match current {
                // Replaced or deleted meanwhile: nothing left to do here.
                None => {
                    let record = state.record(id).ok_or_else(not_found)?;
                    return Ok(self.summary_of(&state, record));
                }
                // A second Claude Code must not work on the same conversation;
                // one stopped meanwhile stays stopped.
                Some((alive, true)) => {
                    self.changed(&state, id);
                    if alive {
                        bail!(
                            "Claude Code を終了できませんでした。新しい設定は次に起動したときに使われます"
                        );
                    }
                    let record = state.record(id).ok_or_else(not_found)?;
                    return Ok(self.summary_of(&state, record));
                }
                Some(_) => {}
            }
        }
        match self.restart(id, viewer, Some(size), None) {
            Ok(summary) => Ok(summary),
            Err(error) => {
                self.changed(&self.state(), id);
                Err(error)
            }
        }
    }

    pub fn stop(&self, id: &str) -> anyhow::Result<Summary> {
        self.state().refuse_preparing(id)?;
        self.end_process(id)
    }

    /// Stops a switch's new task, hidden or not.
    pub fn stop_for_switch(&self, id: &str) -> anyhow::Result<Summary> {
        self.end_process(id)
    }

    fn end_process(&self, id: &str) -> anyhow::Result<Summary> {
        let mut state = self.state();
        state.record(id).ok_or_else(not_found)?;
        state.call_off_switch(id);
        if let Some(live) = state.live.get_mut(id).filter(|live| live.alive) {
            let background = live.background.len(Instant::now());
            tracing::info!(
                "terminal {id}: ending Claude Code on request ({background} in the background)"
            );
            live.stop_requested = true;
            live.process.kill();
        }
        let record = state.record(id).ok_or_else(not_found)?;
        Ok(self.summary_of(&state, record))
    }

    pub fn update(
        &self,
        id: &str,
        title: Option<&str>,
        archived: Option<bool>,
        pinned: Option<bool>,
    ) -> anyhow::Result<Summary> {
        let mut state = self.state();
        state.refuse_preparing(id)?;
        let record = state.record_mut(id).ok_or_else(not_found)?;
        if let Some(title) = title.and_then(launch::user_title) {
            record.title = title;
            record.renamed = true;
        }
        if let Some(archived) = archived {
            record.archived = archived;
        }
        if let Some(pinned) = pinned {
            record.pinned = pinned;
        }
        self.save(&state);
        self.changed(&state, id);
        let record = state.record(id).ok_or_else(not_found)?;
        Ok(self.summary_of(&state, record))
    }

    /// Deletes a task. Claude Code's own record of the conversation stays.
    pub fn remove(&self, id: &str) -> anyhow::Result<Value> {
        self.state().refuse_preparing(id)?;
        Ok(self.delete(id))
    }

    /// Deletes the hidden task of a switch that did not happen.
    pub fn discard_for_switch(&self, id: &str) {
        self.delete(id);
    }

    fn delete(&self, id: &str) -> Value {
        let mut state = self.state();
        if state.record(id).is_none() {
            return json!({ "removed": false });
        }
        let hidden = state
            .record(id)
            .is_some_and(|record| record.usage_fallback_pending);
        state.switches.remove(id);
        if let Some(mut live) = state.live.remove(id) {
            super::prompts::end(&mut live, None);
            if live.alive {
                tracing::info!("terminal {id}: ending Claude Code: the task is removed");
                live.process.kill();
                state.leaving.insert(live.generation, live.exited);
                if live.activity != Activity::Idle {
                    self.options().host.turn_ended();
                }
            }
        }
        state.records.retain(|record| record.id != id);
        state.viewers.remove(id);
        self.inner.watchers.drop_task(id);
        self.delete_mcp_file(id);
        self.save(&state);
        if !hidden {
            self.options()
                .host
                .event(Event::Removed { id: id.to_string() });
        }
        json!({ "removed": true })
    }
}
