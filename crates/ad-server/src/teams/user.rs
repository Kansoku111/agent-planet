//! What the user does with a team: starting one, its settings, stopping and removing its
//! children, answering their approvals, and the consent to how Claude Code is paid.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ad_claude::auth::{AUTH_REQUIRED, Confirmation};
use ad_claude::manager::NewTask as TerminalTask;
use ad_codex::{Image, NewTask as CodexTask};
use ad_config::settings::TeamSettings;
use ad_core::PermissionMode;
use anyhow::{Context as _, anyhow, bail};
use futures::FutureExt as _;
use serde_json::{Map, Value, json};

use super::children::resume_key;
use super::deliver::Extra;
use super::model::{Child, ChildKind, Followup, LeaderKind, Route, Team};
use super::{RETIRED, Teams, fallback, now_ms, prompts, retired_message, tools};
use crate::tasks::owner::OwnedTask;

const LEADER_TITLE: &str = "エージェントチーム";
const NO_CHILD: &str = "この子は見つかりません";
const DISMISSED: &str = "ユーザーが質問を閉じました。これは回答・承認ではありません。未確定の前提を承認済みとみなさず、必要な対応を判断してください。";
const SETTINGS_CHANGED: &str = "すでに動いている子はそのままのモデルと推論レベルで続けます。次の spawn は指定がなければ均等に選びます。指定する場合は model、provider、effort を使ってください。既定の推論レベルを選ぶには effort: null を指定します。返事は要りません。";
/// How long a removal waits for a child's stopped turn to end, so that its cost is kept.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// `team.create`.
#[derive(Debug, Default)]
pub struct CreateRequest {
    pub workspace: String,
    /// A patch over the saved team settings.
    pub choices: Value,
    pub auth: Option<Confirmation>,
}

/// `team.changeLeader`.
#[derive(Debug, Default)]
pub struct LeaderChange {
    pub model: String,
    pub effort: Option<String>,
    pub auth: Option<Confirmation>,
}

/// The settings keys a running team's panel may change.
fn changeable(patch: &Value) -> Value {
    let keys = [
        "models",
        "maxChildren",
        "retiredProviders",
        "leaderFallback",
        "fallbackEffort",
        "toolMode",
    ];
    let mut allowed = Map::new();
    for key in keys {
        if let Some(value) = patch.get(key) {
            allowed.insert(key.to_string(), value.clone());
        }
    }
    Value::Object(allowed)
}

fn leader_label(config: &TeamSettings, catalog: &Value) -> String {
    prompts::model_lines(config, catalog).join("\n") + &config.max_children.to_string()
}

impl Teams {
    // ------------------------------------------------------------- Claude consent

    /// `team.claudeAuth`: how Claude Code would be paid for in a folder, to ask the user.
    /// What a team's panel shows is good only for that team.
    pub async fn inspect_claude_auth(
        &self,
        workspace: &str,
        team_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        let team = team_id.map(|id| self.require(id)).transpose()?;
        let folder = team.as_ref().map_or(workspace, |team| &team.workspace);
        let folder = Path::new(folder);
        if !folder.is_absolute() || !folder.is_dir() {
            bail!("作業フォルダが見つかりません");
        }
        let auth = self.app()?.claude_auth.clone();
        if !auth.claude_found() {
            bail!(
                "Claude Code（claude コマンド）が見つかりません。インストールしてから再確認してください。"
            );
        }
        let inspection = auth.inspect(folder).await;
        if let Some(challenge) = &inspection.challenge {
            self.lock()
                .challenges
                .insert(challenge.clone(), team.map(|team| team.id));
        }
        Ok(serde_json::to_value(inspection)?)
    }

    /// Takes the user's confirmation, shown for `team` (None: not for a team).
    pub async fn confirm_claude(
        &self,
        workspace: &Path,
        confirmation: &Confirmation,
        team: Option<&str>,
    ) -> anyhow::Result<()> {
        let shown_for = self.lock().challenges.remove(&confirmation.challenge);
        // A sign-in nothing was recorded for was shown outside a team.
        if shown_for.flatten().as_deref() != team {
            bail!(AUTH_REQUIRED);
        }
        self.app()?
            .claude_auth
            .confirm(workspace, confirmation)
            .await
    }

    // ------------------------------------------------------------- starting a team

    /// `team.create`: a leader with the team's tools, as the user chose it.
    pub async fn create(self: &Arc<Self>, request: CreateRequest) -> anyhow::Result<Value> {
        let app = self.app()?;
        if app.tasks.closing() {
            bail!("アプリを終了しています");
        }
        let workspace = crate::tasks::resolve_workspace(&request.workspace)
            .await?
            .to_string_lossy()
            .into_owned();
        let settings = app.backend.settings.get();
        let saved = &settings.agent_teams;
        let patch = request.choices.as_object().cloned().unwrap_or_default();
        let mut config = saved
            .merged(&Value::Object(patch))
            .map_err(|reason| anyhow!(reason))?;
        config.check_children().map_err(|reason| anyhow!(reason))?;
        // PTC without Node is refused with the reason, as for a task (docs/ptc.md).
        app.tasks.tool_mode(Some(&config.tool_mode))?;
        if RETIRED.contains(&config.leader_provider.as_str()) {
            bail!(retired_message(&config.leader_provider));
        }
        let kind = match config.leader_provider.as_str() {
            "claude" => LeaderKind::Terminal,
            "codex" => LeaderKind::Codex,
            "agy" => LeaderKind::Agy,
            _ => LeaderKind::Thread,
        };
        let catalog = app.team_catalog();
        let (model, effort) = match kind {
            // None is Claude Code's own default.
            LeaderKind::Terminal => (
                config.leader.model.clone().unwrap_or_default(),
                config.leader.effort.clone(),
            ),
            _ => leader_choice(&config)?,
        };
        let current = match kind {
            LeaderKind::Terminal => format!("claude:{model}"),
            LeaderKind::Codex => format!("codex:{model}"),
            LeaderKind::Agy => format!("{}{model}", crate::agy::PREFIX),
            LeaderKind::Thread => tools::model_value_in(
                &catalog,
                prompts::catalog_provider(&config.leader_provider),
                &model,
            ),
        };
        let now = now_ms();
        let mut team = Team {
            id: uuid::Uuid::new_v4().to_string(),
            secret: crate::server::new_token()?,
            workspace: workspace.clone(),
            leader_id: String::new(),
            leader_kind: kind,
            config: Value::Null,
            created_at: now,
            updated_at: now,
            seq: 0,
            children: Vec::new(),
            queue: Vec::new(),
            asks: Vec::new(),
            usage_fallback_routes: None,
            shared_fallback_policy: false,
            leader_fallback_used: false,
            leader_fallback_pending: false,
            leader_fallback_error: None,
            retired_leaders: Vec::new(),
            score_members: Map::new(),
            stopped: false,
            stop_version: 0,
            extra: Map::new(),
            delivery_failed: false,
        };
        // An AGY leader has no fallback (see `check_fallback`): the shared list and the
        // saved choice stay for the other teams.
        let routes = match kind {
            LeaderKind::Agy => {
                config.leader_fallback.clear();
                config.fallback_effort.clear();
                Vec::new()
            }
            _ => app.setup.fallback_routes(),
        };
        if !routes.is_empty() {
            // The whole ordered list is kept, so that a later change of the leader's model
            // still passes over the provider whose limit was reached.
            let routes: Vec<Route> = routes
                .into_iter()
                .map(|route| Route {
                    model: route.model,
                    effort: route.effort,
                })
                .collect();
            let choice = fallback::choose_route(&routes, &current);
            config.leader_fallback = choice.map(|route| route.model.clone()).unwrap_or_default();
            config.fallback_effort = choice.map(|route| route.effort.clone()).unwrap_or_default();
            team.usage_fallback_routes = Some(routes);
            team.shared_fallback_policy = true;
        }
        if !config.leader_fallback.is_empty() {
            config.fallback_effort =
                self.check_fallback(kind, &config.leader_fallback, &config.fallback_effort)?;
            if config.leader_fallback == current {
                bail!("フォールバック先はリーダーと別のモデルを選んでください");
            }
        }
        if let Some(confirmation) = &request.auth {
            self.confirm_claude(Path::new(&workspace), confirmation, None)
                .await?;
        }
        team.config = serde_json::to_value(&config)?;
        let id = team.id.clone();
        let reply = match kind {
            LeaderKind::Terminal => self.lead_with_terminal(team, &config).await?,
            LeaderKind::Codex => {
                self.lead_with_codex(team, &config, &current, effort)
                    .await?
            }
            LeaderKind::Thread => self.lead_with_task(team, &config, current, effort).await?,
            LeaderKind::Agy => self.lead_with_agy(team, &config, &model).await?,
        };
        // An AGY leader's cleared fallback is not the user's choice for the next team.
        let keep_fallback = kind == LeaderKind::Agy || !app.setup.fallback_routes().is_empty();
        self.remember(&config, &workspace, keep_fallback)?;
        self.changed(&id).await;
        let mut result = reply;
        result["team"] = self.summary(&id).context(super::NOT_FOUND)?;
        Ok(result)
    }

    /// Claude Code in its terminal, with the models and level of the user's choice.
    async fn lead_with_terminal(
        self: &Arc<Self>,
        team: Team,
        config: &TeamSettings,
    ) -> anyhow::Result<Value> {
        let app = self.app()?;
        // How it is paid is checked before anything is made.
        let cleared = app.claude.clear_leader(&team.workspace).await?;
        let team_id = team.id.clone();
        let workspace = team.workspace.clone();
        // Recorded before its Claude Code starts, which asks what to start with.
        self.lock().teams.push(team);
        let made = app.claude.create(TerminalTask {
            workspace,
            model: Some(config.leader.model.clone()),
            effort: Some(config.leader.effort.clone()),
            team: Some((json!({ "id": team_id, "role": "leader" }), cleared)),
            ..TerminalTask::default()
        });
        let terminal = match made {
            Ok(terminal) => terminal,
            Err(error) => {
                self.lock().teams.retain(|team| team.id != team_id);
                return Err(error);
            }
        };
        if let Some(team) = self.lock().team_mut(&team_id) {
            team.leader_id = terminal.id.clone();
        }
        Ok(json!({ "terminal": terminal }))
    }

    async fn lead_with_task(
        self: &Arc<Self>,
        mut team: Team,
        config: &TeamSettings,
        model: String,
        effort: Option<String>,
    ) -> anyhow::Result<Value> {
        let app = self.app()?;
        let effort = effort.unwrap_or_default();
        // An unknown model or a missing key is refused before anything is made.
        app.setup.select(&model, &effort)?;
        let team_id = team.id.clone();
        let mode = if config.leader_bypass {
            PermissionMode::FullAccess
        } else {
            PermissionMode::WorkspaceWrite
        };
        // Recorded before the task exists, so that its first turn finds its team.
        team.leader_id = String::new();
        let workspace = team.workspace.clone();
        self.lock().teams.push(team);
        let made = app
            .tasks
            .create_owned(
                OwnedTask {
                    workspace,
                    model,
                    effort,
                    mode,
                    tool_mode: super::model::tool_mode(config),
                    mark: ("team", json!({ "id": team_id, "role": "leader" })),
                },
                LEADER_TITLE,
            )
            .await;
        let thread_id = match made {
            Ok(id) => id,
            Err(error) => {
                self.lock().teams.retain(|team| team.id != team_id);
                return Err(error);
            }
        };
        if let Some(team) = self.lock().team_mut(&team_id) {
            team.leader_id = thread_id.clone();
        }
        let thread = app
            .tasks
            .summary_of(&thread_id)
            .context("リーダーを作れませんでした")?;
        Ok(json!({ "thread": thread }))
    }

    async fn lead_with_codex(
        self: &Arc<Self>,
        mut team: Team,
        config: &TeamSettings,
        value: &str,
        effort: Option<String>,
    ) -> anyhow::Result<Value> {
        let app = self.app()?;
        if app.gp.runner.cached_models().is_empty() {
            let _ = app.gp.runner.models(false).await;
        }
        if !app.team_catalog()["models"]
            .as_array()
            .is_some_and(|models| models.iter().any(|entry| entry["value"] == value))
            || app.backend.settings.get().model_visibility.get(value) == Some(&false)
        {
            bail!("Codexリーダーのモデルを選び直してください");
        }
        let mode = if config.leader_bypass {
            "danger-full-access"
        } else {
            "workspace-write"
        };
        let summary = app
            .gp
            .runner
            .create(CodexTask {
                workspace: team.workspace.clone(),
                model: Some(value.trim_start_matches("codex:").to_string()),
                effort,
                permission_mode: Some(mode.into()),
                team: Some(json!({ "id": team.id, "role": "leader" })),
                ..CodexTask::default()
            })
            .await?;
        let task_id = summary["id"]
            .as_str()
            .context("Codex タスクを作れませんでした")?
            .to_string();
        if let Some(folder) = summary["workspace"].as_str() {
            team.workspace = folder.to_string();
        }
        team.leader_id = task_id.clone();
        let team_id = team.id.clone();
        self.lock().teams.push(team.clone());
        let ready = async {
            self.mount_codex_leader(&team).await?;
            app.gp
                .runner
                .update(
                    &task_id,
                    ad_codex::Patch {
                        title: Some(LEADER_TITLE.into()),
                        ..Default::default()
                    },
                )
                .await
        }
        .await;
        match ready {
            Ok(mut summary) => {
                self.decorate_codex(&mut summary);
                app.hub.broadcast("codexTask", json!({ "task": summary }));
                Ok(json!({ "codex": summary }))
            }
            Err(error) => {
                self.lock().teams.retain(|team| team.id != team_id);
                let _ = app.gp.runner.remove(&task_id).await;
                Err(error)
            }
        }
    }

    /// Antigravity's own agent over ACP, with the team's tools as an MCP server. AGY asks
    /// for permissions in the leader's view as it is set up to; a leader that runs without
    /// approvals gets the full-access mode (AGY's own `auto` still asks).
    async fn lead_with_agy(
        self: &Arc<Self>,
        mut team: Team,
        config: &TeamSettings,
        model: &str,
    ) -> anyhow::Result<Value> {
        let app = self.app()?;
        if let Some(reason) = app
            .agy
            .unusable(model)
            .or_else(|| app.agy.credits_refusal())
        {
            bail!(reason);
        }
        let mode = if config.leader_bypass {
            ad_claude::agy_tasks::FULL_ACCESS
        } else {
            "default"
        };
        let summary = app.agy_tasks.create(ad_claude::agy_tasks::NewTask {
            workspace: team.workspace.clone(),
            model: Some(model.to_string()),
            mode: Some(mode.into()),
            team: Some(json!({ "id": team.id, "role": "leader" })),
            ..Default::default()
        })?;
        let task_id = summary["id"]
            .as_str()
            .context("AGY タスクを作れませんでした")?
            .to_string();
        team.leader_id = task_id.clone();
        let team_id = team.id.clone();
        self.lock().teams.push(team.clone());
        let ready = async {
            self.mount_agy_leader(&team).await?;
            app.agy_tasks
                .update(
                    &task_id,
                    ad_claude::agy_tasks::Patch {
                        title: Some(LEADER_TITLE.into()),
                        ..Default::default()
                    },
                )
                .await
        }
        .await;
        match ready {
            Ok(mut summary) => {
                self.decorate_agy(&mut summary);
                app.hub.broadcast("agyTask", json!({ "task": summary }));
                Ok(json!({ "agy": summary }))
            }
            Err(error) => {
                let grant = {
                    let mut state = self.lock();
                    state.teams.retain(|team| team.id != team_id);
                    state.codex_mounts.remove(&task_id)
                };
                if let Some(grant) = grant {
                    app.builtin_mcp.http.revoke(&grant);
                }
                let _ = app.agy_tasks.remove(&task_id).await;
                Err(error)
            }
        }
    }

    /// The chosen composition is what the next team starts with.
    fn remember(
        &self,
        config: &TeamSettings,
        workspace: &str,
        keep_fallback: bool,
    ) -> anyhow::Result<()> {
        let app = self.app()?;
        let before = app.config_view();
        let mine = app.backend.my_pc().to_path_buf();
        app.backend.settings.mutate(|settings| {
            if Path::new(workspace) != mine
                && !settings.workspaces.iter().any(|entry| entry == workspace)
            {
                settings.workspaces.insert(0, workspace.to_string());
            }
            let mut next = config.clone();
            // A choice resolved from the shared list, or none for a leader without fallback, is
            // no preference of the team's own.
            if keep_fallback {
                next.leader_fallback = settings.agent_teams.leader_fallback.clone();
                next.fallback_effort = settings.agent_teams.fallback_effort.clone();
            }
            settings.agent_teams = next;
            Ok(())
        })?;
        app.publish_config(&before);
        Ok(())
    }

    // ------------------------------------------------------------- the panel

    fn editable(&self, team_id: &str) -> anyhow::Result<Team> {
        let team = self.require(team_id)?;
        if team.is_retired_eco() {
            bail!(super::RETIRED_ECO);
        }
        Ok(team)
    }

    fn reply(&self, team_id: &str) -> anyhow::Result<Value> {
        let team = self.summary(team_id).context(super::NOT_FOUND)?;
        Ok(json!({ "team": team }))
    }

    /// `team.update`: child choices are reported to the leader; a fallback only affects a
    /// later limit.
    pub async fn update_config(
        self: &Arc<Self>,
        team_id: &str,
        patch: &Value,
        auth: Option<Confirmation>,
    ) -> anyhow::Result<Value> {
        let team = self.editable(team_id)?;
        if let Some(confirmation) = &auth {
            self.confirm_claude(Path::new(&team.workspace), confirmation, Some(team_id))
                .await?;
        }
        let team = self.editable(team_id)?;
        let current = team.settings();
        let mut next = current
            .merged(&changeable(patch))
            .map_err(|reason| anyhow!(reason))?;
        let fallback_changed = next.leader_fallback != current.leader_fallback
            || next.fallback_effort != current.fallback_effort;
        if fallback_changed {
            if team.shared_fallback_policy {
                bail!("このチームのフォールバックは開始時の共通設定で固定されています");
            }
            if self.lock().switching.contains(team_id) || team.leader_fallback_pending {
                bail!("リーダーの切り替え中はフォールバックを変更できません");
            }
            if team.leader_fallback_used {
                bail!("このチームではフォールバックを使用済みです");
            }
            if !next.leader_fallback.is_empty() {
                next.fallback_effort = self.check_fallback(
                    team.leader_kind,
                    &next.leader_fallback,
                    &next.fallback_effort,
                )?;
                if self.leader_model(&team).as_deref() == Some(next.leader_fallback.as_str()) {
                    bail!("フォールバック先はリーダーと別のモデルを選んでください");
                }
            }
        }
        next.check_children().map_err(|reason| anyhow!(reason))?;
        let tool_mode_changed = next.tool_mode != current.tool_mode;
        if tool_mode_changed {
            // As the old app: a turn already running keeps its tools, so the change waits
            // until the team's own tasks are quiet.
            if self.tool_mode_busy(&team) {
                bail!("実行中はPTCを変更できません");
            }
            self.app()?.tasks.tool_mode(Some(&next.tool_mode))?;
        }
        let catalog = self.app()?.team_catalog();
        let before = leader_label(&current, &catalog);
        let saved = serde_json::to_value(&next)?;
        if let Some(team) = self.lock().team_mut(team_id) {
            team.config = saved;
            team.updated_at = now_ms();
        }
        self.save().await;
        if tool_mode_changed {
            let tasks = self.own_tasks(&team);
            self.app()?
                .tasks
                .set_tool_mode(&tasks, super::model::tool_mode(&next))
                .await?;
        }
        self.emit(team_id);
        if leader_label(&next, &catalog) != before {
            let mut lines = vec![format!(
                "ユーザーがこのチームの設定を変えました。いまから使えるモデル（同時に開ける子は {} 人まで）:",
                next.max_children
            )];
            lines.extend(prompts::model_lines(&next, &catalog));
            lines.push(SETTINGS_CHANGED.into());
            self.notice(team_id, lines.join("\n"));
        } else {
            self.pump(team_id);
        }
        self.reply(team_id)
    }

    /// `team.changeLeader`.
    pub async fn change_leader(
        self: &Arc<Self>,
        team_id: &str,
        change: LeaderChange,
    ) -> anyhow::Result<Value> {
        self.require(team_id)?;
        self.change_leader_model(
            team_id,
            &change.model,
            change.effort.as_deref(),
            change.auth.as_ref(),
        )
        .await?;
        self.changed(team_id).await;
        self.reply(team_id)
    }

    /// `team.approve`: the user decided an approval in the team's panel.
    pub async fn approve(
        &self,
        team_id: &str,
        approval_id: &str,
        allow: bool,
    ) -> anyhow::Result<Value> {
        if !self
            .lock()
            .approvals
            .iter()
            .any(|approval| approval.id == approval_id && approval.team_id == team_id)
        {
            bail!("この承認はすでに終わっています");
        }
        self.settle(approval_id, allow).await?;
        self.reply(team_id)
    }

    /// `team.dismissAsk`: all open questions without an ID.
    pub async fn dismiss_ask(
        self: &Arc<Self>,
        team_id: &str,
        ask_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        self.editable(team_id)?;
        let dismissed: Vec<String> = {
            let mut state = self.lock();
            let team = state.team_mut(team_id).context(super::NOT_FOUND)?;
            team.asks
                .iter_mut()
                .filter(|ask| !ask.done && ask_id.is_none_or(|id| ask.id == id))
                .map(|ask| {
                    ask.done = true;
                    format!("- {}", prompts::clip(&ask.text, 240))
                })
                .collect()
        };
        if !dismissed.is_empty() {
            self.notice(team_id, format!("{DISMISSED}\n{}", dismissed.join("\n")));
            self.save().await;
        }
        self.reply(team_id)
    }

    /// `team.deliver`: another try at a report the leader did not take.
    pub async fn retry_delivery(self: &Arc<Self>, team_id: &str) -> anyhow::Result<Value> {
        self.editable(team_id)?;
        if let Some(team) = self.lock().team_mut(team_id) {
            team.delivery_failed = false;
        }
        self.pump(team_id);
        self.changed(team_id).await;
        self.reply(team_id)
    }

    // ------------------------------------------------------------- one child

    fn child_of(&self, team_id: &str, child_id: &str) -> anyhow::Result<(Team, Child)> {
        let team = self.require(team_id)?;
        let child = team.child(child_id).context(NO_CHILD)?.clone();
        Ok((team, child))
    }

    fn agent_child(&self, team_id: &str, child_id: &str) -> anyhow::Result<(Team, Child)> {
        let found = self.child_of(team_id, child_id)?;
        if found.1.kind != ChildKind::Agent {
            bail!(NO_CHILD);
        }
        Ok(found)
    }

    /// `team.message`: the user writes to a child. Its reply also goes to the leader, as a
    /// report it did not ask for, while the child is open. While a Claude child works the
    /// message waits for its turn to end (or `steerFollowup` gives it at once); one that
    /// only waits for the background takes it at once.
    pub async fn message_child(
        self: &Arc<Self>,
        team_id: &str,
        child_id: &str,
        text: &str,
        images: Vec<Image>,
    ) -> anyhow::Result<Value> {
        let (team, child) = self.child_of(team_id, child_id)?;
        if team.is_retired_eco() {
            bail!(super::RETIRED_ECO);
        }
        if RETIRED.contains(&child.provider.as_str()) {
            bail!(retired_message(&child.provider));
        }
        let text = text.trim();
        if text.is_empty() && images.is_empty() {
            bail!("送る内容を書いてください");
        }
        let task = child.task_id.clone().context(NO_CHILD)?;
        match child.kind {
            ChildKind::Agent => {
                if !images.is_empty() {
                    bail!("この子には画像を送れません");
                }
                if self.claude.running(&task) {
                    let id = uuid::Uuid::new_v4().to_string();
                    let followup = Followup {
                        id: id.clone(),
                        text: text.to_string(),
                        at: now_ms(),
                        extra: Map::new(),
                    };
                    if let Some(child) = self.lock().child_mut(team_id, child_id) {
                        child.followups.push(followup);
                    }
                    self.give_followups(team_id, child_id);
                    self.save().await;
                    self.emit(team_id);
                    // The turn may have ended, and looked for waiting messages, while this one
                    // was put in: then nothing else would send it.
                    if !self.claude.running(&task) {
                        self.flush_child(team_id, child_id).await;
                        let failed = self.lock().child_mut(team_id, child_id).and_then(|child| {
                            let waiting = child.followups.iter().find(|f| f.id == id)?;
                            waiting.extra.get("error")?.as_str().map(str::to_string)
                        });
                        if let Some(error) = failed {
                            bail!(error);
                        }
                    }
                } else {
                    self.run_agent(&team, child_id, text)?;
                }
            }
            ChildKind::Codex => {
                // As the leader's messages go: a custom model's worker is mounted first.
                self.preset_guard(child.work_folder(&team), Some(&task))?;
                self.send_codex(&team, &child, &task, text, images).await?;
            }
            ChildKind::Thread => bail!(NO_CHILD),
        }
        self.reply(team_id)
    }

    /// `team.steerFollowup`: gives a waiting message to the turn that runs now.
    pub async fn steer_followup(
        &self,
        team_id: &str,
        child_id: &str,
        followup_id: &str,
    ) -> anyhow::Result<Value> {
        let (_, child) = self.agent_child(team_id, child_id)?;
        let item = child
            .followups
            .iter()
            .find(|followup| followup.id == followup_id);
        let steered = match (item, &child.task_id) {
            (Some(item), Some(task)) => {
                self.claude.running(task) && self.claude.steer(task, &item.text)
            }
            _ => false,
        };
        if steered {
            if let Some(child) = self.lock().child_mut(team_id, child_id) {
                child
                    .followups
                    .retain(|followup| followup.id != followup_id);
            }
            self.changed(team_id).await;
        }
        let mut reply = self.reply(team_id)?;
        reply["steered"] = steered.into();
        Ok(reply)
    }

    /// `team.dropFollowup`.
    pub async fn drop_followup(
        &self,
        team_id: &str,
        child_id: &str,
        followup_id: &str,
    ) -> anyhow::Result<Value> {
        self.agent_child(team_id, child_id)?;
        if let Some(child) = self.lock().child_mut(team_id, child_id) {
            child
                .followups
                .retain(|followup| followup.id != followup_id);
        }
        self.changed(team_id).await;
        self.reply(team_id)
    }

    /// `team.removeChild`: the child and its conversation go, not the files it changed.
    pub async fn remove_child(
        self: &Arc<Self>,
        team_id: &str,
        child_id: &str,
    ) -> anyhow::Result<Value> {
        let (_, child) = self.child_of(team_id, child_id)?;
        if !self.lock().removing_children.insert(child_id.to_string()) {
            bail!("この子は削除中です");
        }
        // Closed, so that a start still on its way does not take it up again.
        if let Some(entry) = self.lock().child_mut(team_id, child_id) {
            entry.closed = true;
        }
        let removed = self.remove_child_task(team_id, &child).await;
        if let Err(error) = removed {
            if let Some(entry) = self.lock().child_mut(team_id, child_id) {
                entry.closed = child.closed;
            }
            self.lock().removing_children.remove(child_id);
            self.changed(team_id).await;
            return Err(error);
        }
        let known = self
            .lock()
            .team(team_id)
            .is_some_and(|team| team.child(child_id).is_some());
        if known {
            self.forget_child(team_id, child_id);
        }
        self.lock().removing_children.remove(child_id);
        self.notice(
            team_id,
            format!(
                "ユーザーが子「{}」を削除しました。子の会話は削除されましたが、作業ファイルは残っています。",
                child.name
            ),
        );
        self.save().await;
        Ok(json!({ "removed": true }))
    }

    async fn remove_child_task(&self, team_id: &str, child: &Child) -> anyhow::Result<()> {
        self.capture_scores(team_id);
        self.cancel_timer(&resume_key(&child.id));
        let Some(task) = &child.task_id else {
            return Ok(());
        };
        if child.kind == ChildKind::Agent {
            self.claude.stop(task);
            let deadline = tokio::time::Instant::now() + STOP_WAIT;
            while self.claude.running(task) && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            self.capture_scores(team_id);
        }
        self.remove_task(child.kind, task).await
    }

    /// `team.stopChild`: the leader hears the turn was stopped.
    pub async fn stop_child(&self, team_id: &str, child_id: &str) -> anyhow::Result<Value> {
        let (_, child) = self.child_of(team_id, child_id)?;
        if let Some(task) = &child.task_id {
            self.stop_task(child.kind, task).await?;
        }
        self.reply(team_id)
    }

    /// `team.stopAll`: every working child stops. Their conversations stay; none is
    /// closed.
    pub async fn stop_all(self: &Arc<Self>, team_id: &str) -> anyhow::Result<Value> {
        let children = {
            let mut state = self.lock();
            let team = state.team_mut(team_id).context(super::NOT_FOUND)?;
            team.stopped = true;
            team.stop_version += 1;
            // No waiting instruction may start a child again after the user's stop.
            for child in &mut team.children {
                child.pending.clear();
                child.followups.clear();
            }
            let children = team.children.clone();
            state.working_leaders.remove(team_id);
            children
        };
        let mut stopped = 0;
        // A child that cannot be stopped does not keep the others running: each is tried,
        // and the team is saved and shown before the first failure is told.
        let mut failed = None;
        for child in &children {
            let running = child
                .task_id
                .as_ref()
                .is_some_and(|task| self.task_running(child.kind, task));
            // One waiting to go on after a passing failure stops here, unless a turn runs
            // now: that one is stopped below.
            if self.cancel_timer(&resume_key(&child.id)) && !running {
                if let Some(entry) = self.lock().child_mut(team_id, &child.id) {
                    entry.awaiting = false;
                    entry.resumed = false;
                }
                self.report(
                    team_id,
                    &child.id,
                    "cancelled",
                    "",
                    Extra {
                        by_user: true,
                        ..Extra::default()
                    },
                );
                stopped += 1;
                continue;
            }
            let Some(task) = child.task_id.clone().filter(|_| running) else {
                continue;
            };
            self.lock().user_stopped.insert(child.id.clone());
            let kind = child.kind;
            if let Err(error) = self.stop_task(kind, &task).boxed().await {
                self.lock().user_stopped.remove(&child.id);
                failed.get_or_insert(error);
                continue;
            }
            stopped += 1;
        }
        self.changed(team_id).await;
        if let Some(error) = failed {
            return Err(error);
        }
        let mut reply = self.reply(team_id)?;
        reply["stopped"] = stopped.into();
        Ok(reply)
    }

    /// `team.childTurns`: a Claude child's conversation.
    pub fn child_turns(&self, task_id: &str) -> Value {
        json!({ "turns": self.claude.turns(task_id).unwrap_or_default() })
    }
}

/// The leader's model and reasoning level.
fn leader_choice(config: &TeamSettings) -> anyhow::Result<(String, Option<String>)> {
    if config.leader_provider == "gpt" {
        let model = config
            .gpt_leader
            .model
            .clone()
            .or_else(|| {
                config
                    .models
                    .iter()
                    .find(|entry| entry.provider == "gpt")
                    .map(|entry| entry.model.clone())
            })
            .context(
                "GPT のリーダーのモデルが決まっていません。チームを始める画面で選んでください",
            )?;
        return Ok((model, config.gpt_leader.effort.clone()));
    }
    let chosen = config
        .rpi_leader
        .as_ref()
        .context("リーダーのモデルが決まっていません。チームを始める画面で選んでください")?;
    Ok((chosen.model.clone(), chosen.effort.clone()))
}
