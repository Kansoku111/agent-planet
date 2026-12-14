//! The children: starting a conversation for one, handing it messages, and how it stands.
//!
//! A child is an ordinary task, a Codex task, or Claude Code or Antigravity's `agy` run
//! without a terminal. All of them work with every permission and ask no questions. A call that an ordinary or Codex
//! child still asks to be allowed goes to its leader ([`super::deliver`]); a Claude
//! child asks nobody: what it may not do is denied and listed in its report.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ad_claude::agy;
use ad_claude::headless::{Cli, Extras, NewSession};
use ad_codex::Image;
use ad_codex::runner::{NewTask as CodexTask, Patch};
use ad_config::model_value::CUSTOM_PREFIX;
use ad_config::settings::{CUSTOM_PROVIDER, TeamSettings};
use ad_core::PermissionMode;
use anyhow::{Context as _, anyhow, bail};
use serde_json::{Map, Value, json};

use super::model::{Child, ChildKind, LeaderKind, Team};
use super::prompts::{self, Side};
use super::{Teams, now_ms, tools};
use crate::gp;
use crate::tasks::Changes;
use crate::tasks::model::Thread;
use crate::tasks::owner::{self, McpScope, OwnedTask, TurnPolicy};

/// A team's child compacts no later than at this many tokens (features.md 2.6).
pub const CHILD_COMPACTION_CAP: u64 = 400_000;

/// Tools a Claude child does without: those that would stop it waiting for a person, and
/// those that start other agents. A child does its own work, so the team stays the size the
/// user set and everything that runs shows in the team panel.
const CHILD_DISALLOWED: &str = "AskUserQuestion,EnterPlanMode,ExitPlanMode,Task,Agent,Workflow,SendMessage,ListAgents,RemoteTrigger,CronCreate,ScheduleWakeup";

/// Work started before the user stopped the team is not finished after it.
#[derive(Clone, Debug)]
pub struct Guard {
    pub team_id: String,
    pub version: u64,
}

impl Guard {
    pub fn check(&self, teams: &Teams) -> anyhow::Result<()> {
        match teams.lock().team(&self.team_id) {
            None => bail!("チームは削除されました"),
            Some(team) if team.stop_version != self.version => {
                bail!("チームは作業開始前に停止されました")
            }
            Some(_) => Ok(()),
        }
    }
}

/// The role a child was started as, with the instructions the team's settings give it now:
/// the user may edit a running team's roles, and a role removed since leaves the tag only.
struct ChildRole {
    tag: Option<String>,
    harness: Option<String>,
    paired: bool,
}

impl ChildRole {
    fn as_role(&self) -> prompts::Role<'_> {
        prompts::Role {
            tag: self.tag.as_deref(),
            harness: self.harness.as_deref(),
            paired: self.paired,
        }
    }
}

/// The value of the custom model a child runs as.
pub(super) fn custom_value(child: &Child) -> Option<String> {
    (child.provider == CUSTOM_PROVIDER).then(|| format!("{CUSTOM_PREFIX}{}", child.model))
}

fn child_role(team: &Team, child: &Child) -> ChildRole {
    let harness = team
        .settings()
        .models
        .into_iter()
        .find(|entry| {
            entry.same_slot(
                &child.provider,
                &child.model,
                child.effort.as_deref(),
                child.tag.as_deref(),
            )
        })
        .and_then(|entry| entry.harness);
    ChildRole {
        tag: child.tag.clone(),
        harness,
        paired: child.provider == CUSTOM_PROVIDER,
    }
}

impl Teams {
    pub(super) fn guard_of(&self, team: &Team) -> Guard {
        Guard {
            team_id: team.id.clone(),
            version: team.stop_version,
        }
    }

    pub(super) fn task_exists(&self, kind: ChildKind, task: &str) -> bool {
        let Ok(app) = self.app() else { return false };
        match kind {
            ChildKind::Thread => app.tasks.exists(task),
            ChildKind::Codex => app.gp.runner.get(task).is_some(),
            ChildKind::Agent => self.claude.get(task).is_some(),
        }
    }

    pub(super) fn task_running(&self, kind: ChildKind, task: &str) -> bool {
        let Ok(app) = self.app() else { return false };
        match kind {
            ChildKind::Thread => app.tasks.running(task),
            ChildKind::Codex => app.gp.runner.running(task),
            ChildKind::Agent => self.claude.running(task),
        }
    }

    /// A child whose conversation is still being made counts as working.
    pub(super) fn child_busy(&self, child: &Child) -> bool {
        match &child.task_id {
            Some(task) => self.task_running(child.kind, task),
            None => true,
        }
    }

    pub(super) async fn remove_task(&self, kind: ChildKind, task: &str) -> anyhow::Result<()> {
        let app = self.app()?;
        match kind {
            ChildKind::Thread => app.tasks.remove(task).await,
            ChildKind::Codex => app.gp.runner.remove(task).await,
            ChildKind::Agent => {
                self.claude.remove(task);
                Ok(())
            }
        }
    }

    pub(super) async fn stop_task(&self, kind: ChildKind, task: &str) -> anyhow::Result<()> {
        let app = self.app()?;
        match kind {
            ChildKind::Thread => app.tasks.cancel(task),
            ChildKind::Codex => {
                app.gp.runner.stop(task).await?;
            }
            ChildKind::Agent => {
                self.claude.stop(task);
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------- views

    /// `TeamChildState` in web/src/types.ts.
    pub(super) fn child_state(&self, child: &Child) -> &'static str {
        let Some(task) = &child.task_id else {
            return "running";
        };
        let (asking, resuming) = {
            let state = self.lock();
            (
                state
                    .approvals
                    .iter()
                    .any(|approval| approval.child_id == child.id),
                state.timers.contains_key(&resume_key(&child.id)),
            )
        };
        if asking {
            return "approval";
        }
        let Ok(app) = self.app() else { return "idle" };
        let running = self.task_running(child.kind, task);
        // Stopped on a passing failure and going on by itself shortly; a turn started since
        // is running.
        if resuming && !running {
            return "resuming";
        }
        let (exists, pending_approval, failed) = match child.kind {
            ChildKind::Thread => match app.tasks.summary_of(task) {
                Some(summary) => (
                    true,
                    summary["pendingApproval"] == json!(true),
                    summary["status"] == json!("error"),
                ),
                None => (false, false, false),
            },
            ChildKind::Codex => match app.gp.runner.get(task) {
                Some(summary) => (true, false, summary["lastStatus"] == json!("error")),
                None => (false, false, false),
            },
            ChildKind::Agent => match self.claude.get(task) {
                Some(session) => (true, false, session.last_status.as_deref() == Some("error")),
                None => (false, false, false),
            },
        };
        if !exists {
            "removed"
        } else if pending_approval {
            "approval"
        } else if running {
            "running"
        } else if child.closed {
            "closed"
        } else if failed
            || child
                .reports
                .last()
                .is_some_and(|report| report.kind == "error")
        {
            "error"
        } else {
            "idle"
        }
    }

    /// `TeamChild` in web/src/types.ts.
    pub(super) fn child_summary(&self, child: &Child, catalog: &Value) -> Value {
        let last = child.reports.last().map(|report| {
            json!({ "at": report.at, "kind": report.kind, "text": prompts::clip(&report.text, 300) })
        });
        json!({
            "id": child.id,
            "name": child.name,
            "title": child.title,
            "provider": child.provider,
            "model": child.model,
            "modelName": prompts::model_name(&child.provider, &child.model, catalog),
            "effort": child.effort,
            "tag": child.tag,
            "kind": child.kind,
            "taskId": child.task_id,
            "state": self.child_state(child),
            "closed": child.closed,
            "awaiting": child.awaiting,
            "backgroundWork": match (child.kind, &child.task_id) {
                (ChildKind::Agent, Some(task)) => self.claude.waiting(task),
                _ => Vec::new(),
            },
            "pending": child.pending.len(),
            "followups": child.followups.iter()
                .map(|followup| json!({ "id": followup.id, "text": followup.text,
                    "error": followup.extra.get("error") }))
                .collect::<Vec<_>>(),
            "createdAt": child.created_at,
            "updatedAt": child.updated_at,
            "reports": child.reports.len(),
            "lastReport": last,
        })
    }

    pub(super) fn label(&self, child: &Child, catalog: &Value) -> String {
        // Antigravity's models are not in the model list, which keeps them from the app's own
        // agent.
        let name = match self.app() {
            Ok(app) if child.provider == "agy" => app.agy.name_of(&child.model),
            _ => prompts::model_name(&child.provider, &child.model, catalog),
        };
        let tag = child
            .tag
            .as_ref()
            .map(|tag| format!("タグ「{tag}」・"))
            .unwrap_or_default();
        format!(
            "{tag}{name}・{}・effort {}",
            child.provider,
            child.effort.as_deref().unwrap_or("default")
        )
    }

    // ------------------------------------------------------------- what a child starts with

    /// A child without the browser, desktop and image tools: the team keeps children lean
    /// and its spawn did not ask for them.
    fn lean(&self, team: &Team, child: &Child) -> bool {
        team.settings().lean_children && !child.tools
    }

    /// The text of the harness the user chose for this side; empty when it is off.
    pub(super) fn harness(&self, side: Side) -> String {
        let Ok(app) = self.app() else {
            return String::new();
        };
        let settings = app.backend.settings.get();
        let (chosen, enabled) = match side {
            Side::Parent => (
                &settings.tm_parent_harness,
                settings.tm_parent_harness_enabled,
            ),
            Side::Child => (
                &settings.tm_child_harness,
                settings.tm_child_harness_enabled,
            ),
        };
        if enabled {
            chosen.clone()
        } else {
            String::new()
        }
    }

    /// Whether the user's custom instructions apply to a team's member.
    pub(super) fn personalizes(&self, team: &Team, leader: bool) -> bool {
        match team.settings().personalize_mode.as_str() {
            "all" => true,
            "leader" => leader,
            _ => false,
        }
    }

    /// How a turn of a team's ordinary task runs.
    pub(super) fn turn_policy(&self, thread: &Thread) -> Option<TurnPolicy> {
        let mark = owner::team_of(thread)?;
        let team = self.team(mark["id"].as_str()?)?;
        if let Some(child_id) = mark["childId"].as_str() {
            let child = team.child(child_id)?;
            return Some(TurnPolicy {
                tools: Vec::new(),
                prompt: Some(prompts::child_prompt(
                    None,
                    false,
                    &self.harness(Side::Child),
                    child_role(&team, child).as_role(),
                )),
                refresh_prompt: None,
                personalize: self.personalizes(&team, false),
                goals: false,
                builtin_tools: !self.lean(&team, child),
                web_search: true,
                mcp: McpScope::All,
                escalation: true,
                compaction_cap: Some(CHILD_COMPACTION_CAP),
                custom_worker: true,
            });
        }
        if mark["role"] != "leader" || team.leader_kind != LeaderKind::Thread {
            return None;
        }
        let teams = self.weak();
        let id = team.id.clone();
        let initial = team.config.clone();
        let render = self.leader_renderer(&team, false);
        Some(TurnPolicy {
            tools: tools::native(self.weak(), &team.id),
            prompt: Some(render(&team.settings())),
            refresh_prompt: Some(Box::new(move || {
                let teams = teams.upgrade()?;
                let settings = {
                    let state = teams.lock();
                    let current = state.team(&id)?;
                    if current.config == initial {
                        return None;
                    }
                    current.settings()
                };
                Some(render(&settings))
            })),
            personalize: self.personalizes(&team, true),
            goals: true,
            builtin_tools: true,
            web_search: true,
            mcp: McpScope::All,
            escalation: true,
            compaction_cap: None,
            custom_worker: false,
        })
    }

    pub(super) fn leader_prompt(&self, team: &Team, codex: bool) -> String {
        self.leader_renderer(team, codex)(&team.settings())
    }

    // Keep the turn's harness and catalog: looking up model names should not read
    // accounts again on every request after a change to the child limit.
    fn leader_renderer(
        &self,
        team: &Team,
        codex: bool,
    ) -> impl Fn(&TeamSettings) -> String + use<> {
        let workspace = team.workspace.clone();
        let catalog = self
            .app()
            .map(|app| app.team_catalog())
            .unwrap_or(Value::Null);
        let harness = self.harness(Side::Parent);
        move |settings| {
            prompts::leader_prompt(&prompts::LeaderPrompt {
                workspace: &workspace,
                max_children: settings.max_children,
                models: &prompts::model_lines(settings, &catalog),
                codex,
                lean: settings.lean_children,
                harness: &harness,
            })
        }
    }

    /// The file a Claude child reads its instructions from, rewritten before each turn so
    /// that a resumed conversation reads the current ones.
    fn write_child_prompt(
        &self,
        team: &Team,
        child: &Child,
        told: Option<&str>,
    ) -> anyhow::Result<PathBuf> {
        let role = child_role(team, child);
        let mut text = prompts::child_prompt(
            Some(&child.name),
            true,
            &self.harness(Side::Child),
            role.as_role(),
        );
        if let Some(told) = told {
            text = format!("{text}\n\n{told}");
        }
        if self.personalizes(team, false) {
            let own = self
                .app()?
                .backend
                .settings
                .get()
                .custom_instructions(true, Some(&child.model));
            let section = ad_claude::launch::instructions_section(&own);
            if !section.is_empty() {
                text = format!("{text}\n\n{section}");
            }
        }
        self.write_file(&team.id, &format!("{}.md", child.id), &text)
    }

    fn write_file(&self, team_id: &str, name: &str, text: &str) -> anyhow::Result<PathBuf> {
        let folder = self.team_folder(team_id);
        std::fs::create_dir_all(&folder).context("チームのファイルを作れません")?;
        let file = folder.join(name);
        crate::tasks::store::write_atomic(&file, text.as_bytes())?;
        Ok(file)
    }

    /// The image server of a child that is not lean, if image generation is on. A new
    /// grant replaces the one the child had.
    fn child_images(
        &self,
        team: &Team,
        child: &Child,
    ) -> anyhow::Result<Option<ad_builtin_mcp::ServerSpec>> {
        if self.lean(team, child) {
            return Ok(None);
        }
        let app = self.app()?;
        let granted = match gp::grant_image_server(&app, PathBuf::from(child.work_folder(team))) {
            Ok(granted) => granted,
            Err(error) => {
                tracing::warn!("a team child starts without image generation: {error:#}");
                None
            }
        };
        let Some((grant, spec)) = granted else {
            return Ok(None);
        };
        if let Some(old) = self.lock().child_grants.insert(child.id.clone(), grant.id) {
            app.builtin_mcp.http.revoke(&old);
        }
        Ok(Some(spec))
    }

    /// An Antigravity child's instructions, which go before its first message: `agy` has no
    /// flag for them.
    fn agy_instructions(&self, team: &Team, child: &Child) -> anyhow::Result<String> {
        let role = child_role(team, child);
        let mut text = prompts::child_prompt(
            Some(&child.name),
            false,
            &self.harness(Side::Child),
            role.as_role(),
        );
        if self.personalizes(team, false) {
            let own = self
                .app()?
                .backend
                .settings
                .get()
                .agy_instructions(Some(&child.model));
            if !own.is_empty() {
                text = format!("{text}\n\n{own}");
            }
        }
        Ok(text)
    }

    /// A Claude child of a custom model: the orchestrator's model, what it is told and its
    /// worker's server, which replaces the one its previous turn had.
    fn claude_worker(
        &self,
        team: &Team,
        child: &Child,
        task: &str,
    ) -> anyhow::Result<Option<(String, String, ad_builtin_mcp::ServerSpec)>> {
        let Some(value) = custom_value(child) else {
            return Ok(None);
        };
        let app = self.app()?;
        let (model, told, grant, spec) =
            app.bridge
                .claude_worker(task, &value, Path::new(child.work_folder(team)))?;
        if let Some(old) = self.lock().worker_grants.insert(child.id.clone(), grant) {
            app.builtin_mcp.http.revoke(&old);
        }
        // Its worker calls count from zero for each message, as in a terminal.
        app.bridge.new_request(task);
        Ok(Some((model, told, spec)))
    }

    /// The flags of every turn of a Claude child, and for a custom model's the model its
    /// orchestrator runs now. An Antigravity child gets none of Claude Code's: it keeps its own
    /// tools and MCP servers.
    fn agent_args(
        &self,
        team: &Team,
        child: &Child,
        task: &str,
    ) -> anyhow::Result<(Vec<String>, Option<String>)> {
        if child.provider == "agy" {
            return Ok((agy::worker_args(true), None));
        }
        let worker = self.claude_worker(team, child, task)?;
        let told = worker.as_ref().map(|(_, told, _)| told.as_str());
        let prompt = self.write_child_prompt(team, child, told)?;
        let mut args: Vec<String> = [
            "--permission-mode",
            "bypassPermissions",
            "--disallowedTools",
            CHILD_DISALLOWED,
            "--append-system-prompt-file",
        ]
        .map(String::from)
        .to_vec();
        args.push(path_text(&prompt));
        let mut servers = Map::new();
        if let Some(spec) = self.child_images(team, child)? {
            servers.insert(spec.name.clone(), crate::claude::claude_entry(&spec));
        }
        if let Some((_, _, spec)) = &worker {
            servers.insert(spec.name.clone(), crate::claude::claude_entry(spec));
        }
        if !servers.is_empty() {
            let file = self.write_file(
                &team.id,
                &format!("{}-image-mcp.json", child.id),
                &json!({ "mcpServers": servers }).to_string(),
            )?;
            args.push("--mcp-config".into());
            args.push(path_text(&file));
        }
        // A lean child has no MCP servers but its worker's: their tools would be in every
        // turn. Any other one gets Claude in Chrome, which `-p` leaves out without `--chrome`.
        if self.lean(team, child) {
            args.extend(["--strict-mcp-config", "--no-chrome"].map(String::from));
        } else {
            args.push("--chrome".into());
        }
        Ok((args, worker.map(|(model, _, _)| model)))
    }

    // ------------------------------------------------------------- starting

    /// Starts a new conversation for the child on its task; on failure the child keeps the
    /// conversation it had.
    pub(super) async fn start_task(
        self: &Arc<Self>,
        team_id: &str,
        child_id: &str,
        task: &str,
        guard: &Guard,
    ) -> anyhow::Result<()> {
        // What the conversation being replaced cost stays with the team.
        self.capture_scores(team_id);
        let (previous, kind) = {
            let mut state = self.lock();
            let child = state
                .child_mut(team_id, child_id)
                .context("この子は見つかりません")?;
            (child.task_id.take(), child.kind)
        };
        let mut made = None;
        let result = self
            .make_task(team_id, child_id, task, guard, &mut made)
            .await;
        match result {
            Ok(()) => {
                // The child is no longer found by the old conversation, so its removal
                // leaves the child be.
                if let Some(previous) = previous
                    && let Err(error) = self.remove_task(kind, &previous).await
                {
                    tracing::warn!("team {team_id}: removing a child's old task: {error:#}");
                }
                Ok(())
            }
            Err(error) => {
                let kept = {
                    let mut state = self.lock();
                    match state.child_mut(team_id, child_id) {
                        Some(child) => {
                            child.task_id = previous.clone();
                            true
                        }
                        None => false,
                    }
                };
                if let Some(made) = made {
                    let _ = self.remove_task(kind, &made).await;
                }
                // The team went meanwhile, and its removal did not see the old task.
                if !kept && let Some(previous) = previous {
                    let _ = self.remove_task(kind, &previous).await;
                }
                Err(error)
            }
        }
    }

    /// Why the child must not go on starting: the team went or was stopped, or the child
    /// was closed.
    fn start_check(&self, guard: &Guard, child_id: &str) -> anyhow::Result<(Team, Child)> {
        guard.check(self)?;
        let team = self.require(&guard.team_id)?;
        let child = team
            .child(child_id)
            .context("この子は見つかりません")?
            .clone();
        if child.closed {
            bail!("子「{}」は作業開始前に終了されました", child.name);
        }
        self.preset_guard(child.work_folder(&team), child.task_id.as_deref())?;
        Ok((team, child))
    }

    /// Records the task made for a child before anything of it runs, so that its reports
    /// find the child.
    fn adopt(&self, team_id: &str, child_id: &str, task: &str) -> anyhow::Result<()> {
        let mut state = self.lock();
        let child = state
            .child_mut(team_id, child_id)
            .context("チームは削除されました")?;
        child.task_id = Some(task.to_string());
        Ok(())
    }

    async fn make_task(
        self: &Arc<Self>,
        team_id: &str,
        child_id: &str,
        task: &str,
        guard: &Guard,
        made: &mut Option<String>,
    ) -> anyhow::Result<()> {
        let (team, child) = self.start_check(guard, child_id)?;
        let app = self.app()?;
        // The task's name in the lists; a leader that named the child after its job gets it
        // once.
        let task_title = if child.name == child.title {
            child.title.clone()
        } else {
            format!("{}: {}", child.name, child.title)
        };
        match child.kind {
            ChildKind::Thread => {
                if super::RETIRED.contains(&child.provider.as_str()) {
                    bail!(super::retired_message(&child.provider));
                }
                let model = match custom_value(&child) {
                    Some(value) => value,
                    None => {
                        let catalog = app.team_catalog();
                        let provider = prompts::catalog_provider(&child.provider);
                        tools::model_value_in(&catalog, provider, &child.model)
                    }
                };
                let id = app
                    .tasks
                    .create_owned(
                        OwnedTask {
                            workspace: child.work_folder(&team).to_string(),
                            model,
                            effort: child.effort.clone().unwrap_or_default(),
                            mode: PermissionMode::FullAccess,
                            tool_mode: team.tool_mode(),
                            mark: ("team", json!({ "id": team_id, "childId": child_id })),
                        },
                        &task_title,
                    )
                    .await?;
                *made = Some(id.clone());
                self.adopt(team_id, child_id, &id)?;
                self.start_check(guard, child_id)?;
                let message = prompts::child_task(&child.name, &child.title, task);
                app.tasks.send_from_app(&id, message, Vec::new()).await?;
                // A first message names the task; the team's name for it stands.
                app.tasks
                    .update(
                        &id,
                        Changes {
                            title: Some(task_title),
                            ..Changes::default()
                        },
                    )
                    .await?;
            }
            ChildKind::Codex => {
                let mut servers = Map::new();
                if let Some(spec) = self.child_images(&team, &child)? {
                    servers.insert(spec.name.clone(), gp::codex_mcp_entry(&spec));
                }
                let custom = custom_value(&child);
                // A custom model's orchestrator model is set with its worker before each
                // message ([`Self::send_codex`]).
                let model = match &custom {
                    Some(_) => None,
                    None => Some(child.model.clone()),
                };
                let summary = app
                    .gp
                    .runner
                    .create(CodexTask {
                        workspace: child.work_folder(&team).to_string(),
                        model,
                        custom,
                        effort: child.effort.clone(),
                        permission_mode: Some("danger-full-access".into()),
                        instructions: prompts::child_prompt(
                            Some(&child.name),
                            false,
                            &self.harness(Side::Child),
                            child_role(&team, &child).as_role(),
                        ),
                        mcp_servers: servers,
                        team: Some(json!({ "id": team_id, "childId": child_id })),
                        ..CodexTask::default()
                    })
                    .await?;
                let id = summary["id"]
                    .as_str()
                    .ok_or_else(|| anyhow!("Codex タスクを作れませんでした"))?
                    .to_string();
                *made = Some(id.clone());
                self.adopt(team_id, child_id, &id)?;
                self.start_check(guard, child_id)?;
                app.gp
                    .runner
                    .update(
                        &id,
                        Patch {
                            title: Some(task_title),
                            ..Patch::default()
                        },
                    )
                    .await?;
                self.start_check(guard, child_id)?;
                let message = prompts::cli_task(&child.title, task);
                self.send_codex(&team, &child, &id, &message, Vec::new())
                    .await?;
            }
            ChildKind::Agent => {
                // The flags are written for each turn (`run_agent`), once the session is known:
                // a custom model's worker server is granted to it.
                let session = if child.provider == "agy" {
                    self.claude.create(NewSession {
                        cli: Cli::Agy,
                        workspace: child.work_folder(&team).to_string(),
                        // Its model's ID carries the reasoning level.
                        model: Some(child.model.clone()),
                        instructions: self.agy_instructions(&team, &child)?,
                        ..NewSession::default()
                    })
                } else {
                    self.claude.create(NewSession {
                        workspace: child.work_folder(&team).to_string(),
                        // A custom model's is its orchestrator's, set by `run_agent`.
                        model: custom_value(&child).is_none().then(|| child.model.clone()),
                        effort: child.effort.clone(),
                        ..NewSession::default()
                    })
                };
                *made = Some(session.id.clone());
                self.adopt(team_id, child_id, &session.id)?;
                let (team, _) = self.start_check(guard, child_id)?;
                let message = prompts::cli_task(&child.title, task);
                self.run_agent(&team, child_id, &message)?;
            }
        }
        Ok(())
    }

    /// A preset run that writes in a folder holds it. Members that are ordinary tasks are
    /// asked about by Tasks; the others ask here before they start a turn.
    pub(super) fn preset_guard(&self, workspace: &str, task: Option<&str>) -> anyhow::Result<()> {
        self.app()?.presets.guard_member(workspace, task)
    }

    // ------------------------------------------------------------- messages

    /// Hands a message to the child's conversation; how it got there.
    pub(super) async fn hand(
        self: &Arc<Self>,
        team_id: &str,
        child_id: &str,
        body: &str,
        guard: &Guard,
    ) -> anyhow::Result<&'static str> {
        guard.check(self)?;
        let team = self.require(team_id)?;
        let child = team.child(child_id).context("この子は見つかりません")?;
        let task = child.task_id.clone().with_context(|| {
            format!(
                "子「{}」は起動中です。少し待ってから送ってください",
                child.name
            )
        })?;
        if !self.task_exists(child.kind, &task) {
            bail!("子「{}」のタスクは削除されています", child.name);
        }
        let app = self.app()?;
        let later = |teams: &Teams| -> &'static str {
            if let Some(child) = teams.lock().child_mut(team_id, child_id) {
                child.pending.push(body.to_string());
            }
            "いまの作業が終わりしだい渡します"
        };
        const STEERED: &str = "作業中のところへ割り込みで渡しました";
        match child.kind {
            ChildKind::Thread => {
                if app.tasks.running(&task) {
                    let steered = app.tasks.steer_from_app(&task, body.to_string()).await?;
                    guard.check(self)?;
                    return Ok(if steered { STEERED } else { later(self) });
                }
                app.tasks
                    .send_from_app(&task, body.to_string(), Vec::new())
                    .await?;
            }
            ChildKind::Codex => {
                if app.gp.runner.running(&task) {
                    let steered = app.gp.runner.steer(&task, body, Vec::new()).await?;
                    guard.check(self)?;
                    return Ok(if steered { STEERED } else { later(self) });
                }
                self.preset_guard(child.work_folder(&team), Some(&task))?;
                self.send_codex(&team, child, &task, body, Vec::new())
                    .await?;
            }
            ChildKind::Agent => {
                // A Claude child that works reads it at its next step.
                if self.claude.running(&task) {
                    return Ok(if self.claude.steer(&task, body) {
                        STEERED
                    } else {
                        later(self)
                    });
                }
                self.run_agent(&team, child_id, body)?;
            }
        }
        Ok("送りました")
    }

    /// A Claude child takes a message as its next turn, which resumes its conversation.
    pub(super) fn run_agent(&self, team: &Team, child_id: &str, text: &str) -> anyhow::Result<()> {
        let child = team.child(child_id).context("この子は見つかりません")?;
        let task = child.task_id.as_deref().context("この子は起動中です")?;
        self.preset_guard(child.work_folder(team), Some(task))?;
        // The grant of the image server ends with the app, so the flags (and the prompt file
        // they name) are written again.
        let (args, model) = self.agent_args(team, child, task)?;
        self.claude.set_args(task, args)?;
        // A custom model runs on the orchestrator its settings name now.
        if let Some(model) = model
            && self.claude.get(task).and_then(|session| session.model) != Some(model.clone())
        {
            self.claude
                .configure(task, Some(model), child.effort.clone())?;
        }
        self.claude.run(task, text, Extras::default())?;
        Ok(())
    }

    /// A message to a Codex child; a custom model's gets its worker and orchestrator first, as
    /// a Codex task the user runs does.
    pub(super) async fn send_codex(
        &self,
        team: &Team,
        child: &Child,
        task: &str,
        text: &str,
        images: Vec<Image>,
    ) -> anyhow::Result<()> {
        let app = self.app()?;
        self.mount_child_images(team, child, task).await?;
        if custom_value(child).is_some() {
            app.bridge.mount_codex(task).await?;
        }
        app.gp.runner.send(task, text, images).await
    }

    /// A Codex child's image server, granted again in each run of the app: the grant lives in
    /// memory only, and the task's saved servers cannot reach it after a restart (a Codex
    /// leader is mounted the same way, `mount_codex_leader`). A running turn keeps its own.
    async fn mount_child_images(
        &self,
        team: &Team,
        child: &Child,
        task: &str,
    ) -> anyhow::Result<()> {
        let app = self.app()?;
        if self.lock().child_grants.contains_key(&child.id) || app.gp.runner.running(task) {
            return Ok(());
        }
        let Some(meta) = app.gp.runner.meta(task) else {
            return Ok(());
        };
        let mut servers = meta.mcp_servers.clone();
        match self.child_images(team, child)? {
            Some(spec) => {
                servers.insert(spec.name.clone(), gp::codex_mcp_entry(&spec));
            }
            None => {
                servers.remove(gp::IMAGE_SERVER);
            }
        }
        if servers != meta.mcp_servers {
            let patch = Patch {
                mcp_servers: Some(servers),
                ..Patch::default()
            };
            app.gp.runner.update(task, patch).await?;
        }
        Ok(())
    }

    /// A Claude child that has answered and only waits for the background takes the user's
    /// waiting messages now, as its terminal would. True when some went.
    pub(super) fn give_followups(&self, team_id: &str, child_id: &str) -> bool {
        let task = self
            .lock()
            .child_mut(team_id, child_id)
            .filter(|child| !child.followups.is_empty())
            .and_then(|child| child.task_id.clone());
        let Some(task) = task.filter(|task| !self.claude.waiting(task).is_empty()) else {
            return false;
        };
        let followups = self
            .lock()
            .child_mut(team_id, child_id)
            .map(|child| std::mem::take(&mut child.followups))
            .unwrap_or_default();
        let count = followups.len();
        let kept: Vec<_> = followups
            .into_iter()
            .filter(|followup| !self.claude.steer(&task, &followup.text))
            .collect();
        let given = kept.len() < count;
        if let Some(child) = self.lock().child_mut(team_id, child_id) {
            child.followups.splice(0..0, kept);
        }
        given
    }

    /// Messages for a child that was busy when they came: they go together once it is free.
    pub(super) async fn flush_child(self: &Arc<Self>, team_id: &str, child_id: &str) {
        let Some(team) = self.team(team_id) else {
            return;
        };
        let Some(child) = team.child(child_id) else {
            return;
        };
        let Some(task) = child.task_id.clone() else {
            return;
        };
        // What the user wrote to a Claude child while it worked goes along with what the
        // leader sent.
        let follows = child.kind == ChildKind::Agent && !child.followups.is_empty();
        if child.closed
            || (child.pending.is_empty() && !follows)
            || !self.task_exists(child.kind, &task)
            || self.task_running(child.kind, &task)
        {
            return;
        }
        let (pending, followups) = {
            let mut state = self.lock();
            let Some(child) = state.child_mut(team_id, child_id) else {
                return;
            };
            let pending = std::mem::take(&mut child.pending);
            let followups = match child.kind {
                ChildKind::Agent => std::mem::take(&mut child.followups),
                _ => Vec::new(),
            };
            // Only the leader's work is awaited; a turn of the user's alone reports as the
            // user's own.
            if !pending.is_empty() {
                child.awaiting = true;
            }
            (pending, followups)
        };
        let from_leader = !pending.is_empty();
        let text: Vec<String> = pending
            .into_iter()
            .chain(followups.iter().map(|followup| followup.text.clone()))
            .collect();
        let text = text.join("\n\n");
        let sent = match (child.kind, self.app()) {
            (_, Err(error)) => Err(error),
            (ChildKind::Thread, Ok(app)) => app
                .tasks
                .send_from_app(&task, text, Vec::new())
                .await
                .map(|_| ()),
            (ChildKind::Codex, Ok(_)) => {
                match self.preset_guard(child.work_folder(&team), Some(&task)) {
                    Ok(()) => {
                        self.send_codex(&team, child, &task, &text, Vec::new())
                            .await
                    }
                    Err(error) => Err(error),
                }
            }
            (ChildKind::Agent, Ok(_)) => self.run_agent(&team, child_id, &text),
        };
        if let Err(error) = sent {
            if let Some(child) = self.lock().child_mut(team_id, child_id) {
                // The user's messages stay queued, saying why, ahead of any written since.
                let mut kept = followups;
                for followup in &mut kept {
                    followup.extra.insert(
                        "error".into(),
                        Value::from(format!("渡せませんでした: {error:#}")),
                    );
                }
                kept.append(&mut child.followups);
                child.followups = kept;
                if from_leader {
                    child.awaiting = false;
                }
            }
            if from_leader {
                self.report(
                    team_id,
                    child_id,
                    "error",
                    &format!("リーダーからの指示を渡せませんでした: {error:#}"),
                    Default::default(),
                );
            }
        }
        if let Some(child) = self.lock().child_mut(team_id, child_id) {
            child.updated_at = now_ms();
        }
        self.changed(team_id).await;
    }
}

pub(super) fn resume_key(child_id: &str) -> String {
    format!("resume:{child_id}")
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
