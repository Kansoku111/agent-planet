//! Creating a task, starting Claude Code (again), changing its model, and
//! ending or deleting it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context as _, anyhow, bail};
use serde_json::{Value, json};

use super::{
    Event, Lease, Live, Manager, State, Subagents, Summary, TaskMcp, io, not_found, now_ms,
};
use crate::hook_client::{HOOK_URL_ENV, ID_ENV, SECRET_ENV, SUBAGENT_EFFORT_ENV};
use crate::hooks::{self, Activity, Background, HookOptions};
use crate::launch::{self, CODE_MODE_ENV, Env, SUBAGENT_MODEL_ENV, SUBAGENT_MODEL_FORCE_ENV};
use crate::pty::PtyCommand;
use crate::screen::{Mirror, Size};
use crate::store::{Record, write_atomic};

const SETTINGS_FILE: &str = "claude-terminal-settings.json";
/// Apart from the tasks' own, so that a task starting at the same moment never takes it.
const LEADER_SETTINGS_FILE: &str = "claude-team-leader-settings.json";
const INSTRUCTIONS_FILE: &str = "claude-instructions.md";
const LEADER_INSTRUCTIONS_FOLDER: &str = "claude-team-leaders";
const CUSTOM_INSTRUCTIONS_FOLDER: &str = "claude-custom-models";
const TASK_MCP_FOLDER: &str = "claude-task-mcp";

pub const NOT_CLEARED: &str =
    "チームのリーダーは、Claude Code の支払い方法を確認してから起動します";

/// That a team leader's Claude Code may start in a folder, as the check just made said
/// ([`Manager::clear_leader`]). It holds the `claude` and environment that were checked,
/// and is good for one start.
pub struct Cleared {
    workspace: String,
    claude: PathBuf,
    env: Env,
}

/// The environment can hold keys.
impl std::fmt::Debug for Cleared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cleared")
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

const CLAUDE_MISSING: &str = "Claude Code（claude コマンド）が見つかりません。Claude Code をインストールしてから開き直してください。";

/// A new random ID or secret.
fn random_hex(bytes: usize) -> anyhow::Result<String> {
    let mut random = vec![0u8; bytes];
    getrandom::fill(&mut random).map_err(|error| anyhow!("no random numbers: {error}"))?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Refuses a model or level that must not become a flag of `claude`. Whatever takes either
/// from a window checks it with this.
pub fn check_choice(model: Option<&str>, effort: Option<&str>) -> anyhow::Result<()> {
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
    /// Set for a team's leader: its mark (`{id, role}`), and the check it passed.
    pub team: Option<(Value, Cleared)>,
    /// The custom model (`custom:<id>`) the user starts it as. Left out with `model`, the
    /// task takes the last choice, custom or not.
    pub custom: Option<String>,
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
        let (team, cleared) = task.team.unzip();
        let host = &self.options().host;
        let chosen = task.custom.is_some();
        // The last choice is kept only while that custom model still runs on Claude Code.
        let custom = task.custom.or_else(|| {
            (task.model.is_none())
                .then(|| state.defaults.custom.clone())
                .flatten()
                .filter(|custom| host.custom_model(custom).is_some())
        });
        let model = match &custom {
            Some(custom) => Some(
                host.custom_model(custom)
                    .context("このカスタムモデルは Claude Code タスクで使えません")?,
            ),
            None => task.model.unwrap_or_else(|| state.defaults.model.clone()),
        };
        let mut record = Record {
            id: id.clone(),
            workspace: task.workspace.clone(),
            renamed: title.is_some(),
            title: title.unwrap_or_else(|| launch::DEFAULT_TITLE.to_string()),
            usage_fallback_pending: from.is_some(),
            usage_fallback_from: from,
            session_id: uuid::Uuid::new_v4().to_string(),
            created_at: now,
            updated_at: now,
            model,
            effort: task.effort.unwrap_or_else(|| state.defaults.effort.clone()),
            custom,
            code_mode,
            ..Record::default()
        };
        if let Some(team) = team {
            record.extra.insert("team".into(), team);
        }
        state.records.push(record);
        let size = task.size.unwrap_or(FIRST_SIZE);
        if let Err(error) = self.start(&mut state, &id, size, None, cleared) {
            state.records.retain(|record| record.id != id);
            return Err(error);
        }
        if chosen && let Some(record) = state.record(&id) {
            let (model, custom) = (record.model.clone(), record.custom.clone());
            state.defaults.model = model;
            state.defaults.custom = custom;
        }
        self.save(&state);
        self.changed(&state, &id);
        let record = state.record(&id).ok_or_else(not_found)?;
        Ok(self.summary_of(&state, record))
    }

    /// The check a team leader passes before its Claude Code starts in `workspace`.
    pub async fn clear_leader(&self, workspace: &str) -> anyhow::Result<Cleared> {
        let options = self.options();
        let mut env = (options.environment)();
        let Some(claude) = (options.find_claude)(&env) else {
            bail!(CLAUDE_MISSING);
        };
        env.remove_session_markers();
        let refusal = options
            .host
            .team_preflight(claude.clone(), PathBuf::from(workspace), env.clone())
            .await;
        if let Some(why) = refusal {
            bail!(why);
        }
        Ok(Cleared {
            workspace: workspace.to_string(),
            claude,
            env,
        })
    }

    /// As [`Manager::clear_leader`] for a start of the task `id`: `None` for a task of
    /// its own, which needs none.
    pub async fn clear_start(&self, id: &str) -> anyhow::Result<Option<Cleared>> {
        let workspace = {
            let state = self.state();
            let record = state.record(id).ok_or_else(not_found)?;
            super::team_of(record).map(|_| record.workspace.clone())
        };
        match workspace {
            Some(workspace) => self.clear_leader(&workspace).await.map(Some),
            None => Ok(None),
        }
    }

    /// Writes the MCP servers of one start of a task, if it gets any.
    fn task_mcp_file(
        &self,
        record: &Record,
        given: TaskMcp,
    ) -> anyhow::Result<(Option<PathBuf>, Option<Lease>)> {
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
    /// `prompt`: a first message it starts working on. `cleared`: needed for a team's
    /// leader.
    ///
    /// The lock stays held: the spawner never calls the sink from inside
    /// `spawn`, and the output waits until the process is recorded.
    pub(super) fn start(
        &self,
        state: &mut State,
        id: &str,
        size: Size,
        prompt: Option<&str>,
        cleared: Option<Cleared>,
    ) -> anyhow::Result<()> {
        let options = self.options();
        let record = state.record(id).ok_or_else(not_found)?.clone();
        let team = super::team_of(&record);
        let (mut env, claude) = match (team, cleared) {
            // Exactly what the check saw.
            (Some(_), Some(cleared)) if cleared.workspace == record.workspace => {
                (cleared.env, cleared.claude)
            }
            (Some(_), _) => bail!(NOT_CLEARED),
            (None, _) => {
                let env = (options.environment)();
                let Some(claude) = (options.find_claude)(&env) else {
                    bail!(CLAUDE_MISSING);
                };
                (env, claude)
            }
        };
        if !Path::new(&record.workspace).is_dir() {
            bail!("作業フォルダが見つかりません: {}", record.workspace);
        }
        let leader = match team {
            Some(team) => Some(
                options
                    .host
                    .team_launch(id, team, Path::new(&record.workspace))?,
            ),
            None => None,
        };
        let resume = self
            .transcript_file(record.transcript_path.as_deref(), &record.session_id)
            .is_some();
        let settings = options.host.settings();
        // A custom model's orchestrator, read from the settings at each start.
        let custom = match (&record.custom, &leader) {
            (Some(custom), None) => Some(options.host.custom_launch(
                id,
                custom,
                Path::new(&record.workspace),
            )?),
            _ => None,
        };
        // Written at each start, so a resume takes what the settings say now. A team's
        // leader has its own instructions, which carry the user's where the team says so.
        let (standing, instructions_file) = match &leader {
            Some(leader) => (
                leader.instructions.clone(),
                options
                    .data_dir
                    .join(LEADER_INSTRUCTIONS_FOLDER)
                    .join(format!("{id}.md")),
            ),
            None => match &custom {
                Some(custom) => {
                    let mut standing = launch::instructions_section(&settings.instructions);
                    if !standing.is_empty() {
                        standing.push_str("\n\n");
                    }
                    standing.push_str(&custom.instructions);
                    let file = options
                        .data_dir
                        .join(CUSTOM_INSTRUCTIONS_FOLDER)
                        .join(format!("{id}.md"));
                    (standing, file)
                }
                None => (
                    launch::instructions_section(&settings.instructions),
                    options.data_dir.join(INSTRUCTIONS_FILE),
                ),
            },
        };
        if !standing.is_empty() {
            write_atomic(&instructions_file, standing.as_bytes())?;
        }
        // The user's agents can change between starts.
        let denied = launch::unrouted_agents(&options.claude_home, &env);
        // A team's leader hands its work to its children instead, a custom model's
        // orchestrator to its worker.
        let subagents = match (&leader, &custom) {
            (Some(_), _) => Default::default(),
            (None, Some(_)) => Subagents {
                native_off: true,
                ..Subagents::default()
            },
            (None, None) => settings.subagents,
        };
        let hook_settings = hooks::settings(
            &options.hook_program,
            &HookOptions {
                denied_agents: &denied,
                subagent_effort: subagents.effort.is_some(),
                team_leader: leader.is_some(),
            },
        );
        let settings_file = options.data_dir.join(match leader {
            Some(_) => LEADER_SETTINGS_FILE,
            None => SETTINGS_FILE,
        });
        write_atomic(&settings_file, &serde_json::to_vec_pretty(&hook_settings)?)?;
        let mut model = record.model.clone();
        let (mcp, bypass, allowed_tools) = match (leader, custom) {
            (Some(leader), _) => (leader.mcp, leader.bypass, leader.allowed_tools),
            (None, Some(custom)) => {
                model = Some(custom.model);
                (custom.mcp, false, Vec::new())
            }
            (None, None) => (
                options.host.task_mcp(id, Path::new(&record.workspace)),
                false,
                Vec::new(),
            ),
        };
        let (task_mcp, lease) = self.task_mcp_file(&record, mcp)?;

        let text = |path: &Path| path.to_string_lossy().into_owned();
        let session = if resume { "--resume" } else { "--session-id" };
        let mut args = vec![session.to_string(), record.session_id.clone()];
        // These apply to this session only; a `/model` typed in Claude Code
        // would change the user's default everywhere.
        if let Some(model) = &model {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(effort) = &record.effort {
            args.extend(["--effort".into(), effort.clone()]);
        }
        if bypass {
            args.extend(["--permission-mode".into(), "bypassPermissions".into()]);
        }
        // Some flags take a list (--mcp-config, --disallowedTools, --allowedTools), so a
        // flag with one value follows them and the single-value --settings comes last: a
        // prompt after it stays one.
        if let Some(file) = &task_mcp {
            args.extend(["--mcp-config".into(), text(file)]);
        }
        if subagents.native_off {
            args.extend(["--disallowedTools".into(), "Agent,Task".into()]);
        }
        if !allowed_tools.is_empty() {
            args.extend(["--allowedTools".into(), allowed_tools.join(",")]);
        }
        if !standing.is_empty() {
            args.extend([
                "--append-system-prompt-file".into(),
                text(&instructions_file),
            ]);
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
                model: model.clone(),
                effort: record.effort.clone(),
                background: Background::default(),
                started: Instant::now(),
                started_ms,
                session: None,
                input_ms: 0,
                user_input_ms: 0,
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
        // The custom model's orchestrator may have changed since the last start.
        if let Some(record) = state.record_mut(id) {
            record.model = model;
        }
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
        self.restart_cleared(id, viewer, size, prompt, None)
    }

    /// [`Manager::restart`] for a team's leader, which needs what
    /// [`Manager::clear_start`] gave.
    pub fn restart_cleared(
        &self,
        id: &str,
        viewer: Option<u64>,
        size: Option<Size>,
        prompt: Option<&str>,
        cleared: Option<Cleared>,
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
            self.start(&mut state, id, size, prompt, cleared)?;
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
        custom: Option<Option<String>>,
    ) -> anyhow::Result<Summary> {
        // Checked before the running one is ended: a refusal leaves it as it is.
        let running = self.state().live.get(id).is_some_and(|live| live.alive);
        let cleared = match running {
            true => self.clear_start(id).await?,
            false => None,
        };
        let (generation, size, mut exited) = {
            let mut state = self.state();
            state.refuse_handed_over(id)?;
            // A team's leader starts with its team's own tools, which leave no worker.
            if matches!(custom, Some(Some(_)))
                && state.record(id).and_then(super::team_of).is_some()
            {
                bail!("チームのタスクではカスタムモデルを使えません");
            }
            state.call_off_switch(id);
            let record = state.record(id).ok_or_else(not_found)?;
            // A model chosen on its own ends the custom model; a custom model brings its own.
            let custom = match (custom, &model) {
                (Some(custom), _) => custom,
                (None, Some(_)) => None,
                (None, None) => record.custom.clone(),
            };
            let model = match &custom {
                Some(custom) => Some(
                    self.options()
                        .host
                        .custom_model(custom)
                        .context("このカスタムモデルは Claude Code タスクで使えません")?,
                ),
                None => model.unwrap_or_else(|| record.model.clone()),
            };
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
                record.custom = custom.clone();
            }
            state.defaults.custom = custom;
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
        match self.restart_cleared(id, viewer, Some(size), None, cleared) {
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
        // Absent unless the task ran as a custom model.
        let _ = std::fs::remove_file(
            self.options()
                .data_dir
                .join(CUSTOM_INSTRUCTIONS_FOLDER)
                .join(format!("{id}.md")),
        );
        self.save(&state);
        if !hidden {
            self.options()
                .host
                .event(Event::Removed { id: id.to_string() });
        }
        json!({ "removed": true })
    }
}
