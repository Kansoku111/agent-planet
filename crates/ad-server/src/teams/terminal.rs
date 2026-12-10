//! A Claude Code terminal as a team's leader: what it starts with (the old teams-launch.js
//! `leaderLaunch`), how reports are typed into it (teams.js `#pump` and `#deliver`), and
//! what its hooks say of them (`#onLeaderHook`).
//!
//! Unlike an ordinary leader, a terminal gives no answer to a message: the report is typed
//! into its input box, and its UserPromptSubmit hook says whether it was taken. Until then
//! the delivery stays open. Each item's mark (see [`report::mark_of`]) names it in the
//! prompt, so a report taken late, after it was given up, is not sent again.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ad_builtin_mcp::team::SERVER_NAME;
use ad_claude::hooks::Activity;
use ad_claude::manager::{HookReport, Lease, RunState, Summary, TaskMcp, TeamLaunch};
use anyhow::{Context as _, anyhow, bail};
use futures::FutureExt as _;
use serde_json::{Map, Value};

use super::model::{LeaderKind, QueueItem, Team};
use super::prompts::PREFIX;
use super::{NOT_FOUND, RETIRED_ECO, SWITCHED_AWAY, Teams, deliver, now_ms, report, tools};
use crate::claude::{Grant, claude_entry};
use crate::gp;

/// The team's own tools never ask, whatever the permission mode.
const ALLOWED_TOOLS: &str = "mcp__agent-team";
const OTHER_FOLDER: &str = "チームの作業フォルダが変わったため、このリーダーは起動できません";

/// What the Claude Code tasks report of one that may lead a team.
pub enum TerminalReport {
    Changed(Box<Summary>),
    Hook { id: String, report: HookReport },
    Removed(String),
}

/// How a report goes into a terminal leader.
enum Way {
    /// Typed into the running one.
    Type(String),
    /// Not started since the app started: it resumes its conversation on this prompt.
    Restart(String),
}

impl Teams {
    /// What the Claude Code tasks report; only queued, as it comes from inside their calls.
    pub fn terminal_report(&self, report: TerminalReport) {
        let _ = self.events.send(super::Event::Terminal(report));
    }

    /// What the leader `task` starts Claude Code with: the team's tools, its instructions
    /// and, when the user chose it, no permission prompts. Written at each start, as the
    /// server's port may have changed. Called with ad-claude's lock held: nothing of the
    /// Claude Code tasks may be called from here.
    pub(crate) fn leader_launch(
        &self,
        task: &str,
        mark: &Value,
        workspace: &Path,
    ) -> anyhow::Result<TeamLaunch> {
        let team_id = mark["id"].as_str().unwrap_or_default();
        let team = {
            let state = self.lock();
            let team = state.team(team_id).context(NOT_FOUND)?;
            if team.is_retired_eco() {
                bail!(RETIRED_ECO);
            }
            let switching = state.switching.contains(team_id);
            // Being made now: its record is not yet the leader's.
            let current = team.leader_id == task
                || (team.leader_kind == LeaderKind::Terminal && team.leader_id.is_empty())
                || switching;
            let retired = team.retired_leaders.iter().any(|entry| entry.id == task);
            if mark["role"] != "leader"
                || retired
                || !current
                || (team.leader_kind != LeaderKind::Terminal && !switching)
            {
                bail!(SWITCHED_AWAY);
            }
            team.clone()
        };
        if Path::new(&team.workspace) != workspace {
            bail!(OTHER_FOLDER);
        }
        let app = self.app()?;
        let mut instructions = self.leader_prompt(&team, false);
        if self.personalizes(&team, true) {
            let custom = app.backend.settings.get().custom_instructions(true);
            let section = ad_claude::launch::instructions_section(&custom);
            if !section.is_empty() {
                instructions = format!("{instructions}\n\n{section}");
            }
        }
        let mut servers = Map::new();
        let server = tools::server(self.weak(), &team.id, None);
        let (grant, spec) = app.builtin_mcp.grant(SERVER_NAME, server)?;
        servers.insert(
            SERVER_NAME.to_string(),
            claude_entry(&spec.with_tool_timeout(deliver::TOOL_LIMIT)),
        );
        let mut grants = vec![Grant {
            builtin_mcp: app.builtin_mcp.clone(),
            id: grant.id,
        }];
        match gp::grant_image_server(&app, workspace.to_path_buf()) {
            Ok(Some((grant, spec))) => {
                servers.insert(spec.name.clone(), claude_entry(&spec));
                grants.push(Grant {
                    builtin_mcp: app.builtin_mcp.clone(),
                    id: grant.id,
                });
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!("a Claude Code leader starts without image generation: {error:#}");
            }
        }
        let lease: Lease = Box::new(grants);
        Ok(TeamLaunch {
            instructions,
            mcp: TaskMcp {
                servers,
                lease: Some(lease),
            },
            allowed_tools: vec![ALLOWED_TOOLS.to_string()],
            bypass: team.settings().leader_bypass,
        })
    }

    // ------------------------------------------------------------- reports

    /// Types the next reports into the leader when it can take them: running, idle, and
    /// not being typed into by the user. Called by `pump`.
    pub(super) fn pump_terminal(self: &Arc<Self>, team_id: &str) {
        if !self.reports_ready(team_id) {
            return;
        }
        let (Ok(app), Some(team)) = (self.app(), self.team(team_id)) else {
            return;
        };
        let Some(status) = app.claude.status(&team.leader_id) else {
            return;
        };
        match status.state {
            // Ended by the user: the reports wait until they resume it (the panel says so).
            RunState::Exited => return self.emit(team_id),
            RunState::Stopped => {}
            // The end of its turn brings the next report here.
            RunState::Running if status.activity != Activity::Idle => {
                return self.settle_later(team_id);
            }
            RunState::Running => {
                let timing = self.timing();
                if !status.ready {
                    return self.pump_later(team_id, timing.retry);
                }
                let typed = Duration::from_millis(
                    u64::try_from(now_ms() as i64 - status.user_input_ms).unwrap_or(0),
                );
                if typed < timing.typing_quiet {
                    return self.pump_later(team_id, timing.typing_quiet - typed);
                }
            }
        }
        let Some((items, number, version)) = self.take_delivery(team_id) else {
            return;
        };
        self.emit(team_id);
        let teams = self.clone();
        let id = team_id.to_string();
        let stopped = status.state == RunState::Stopped;
        tokio::spawn(async move {
            teams
                .deliver_to_terminal(id, items, number, version, stopped)
                .await;
        });
    }

    pub(super) fn pump_later(self: &Arc<Self>, team_id: &str, delay: Duration) {
        let id = team_id.to_string();
        self.later(format!("gather:{team_id}"), delay, move |teams| {
            async move { teams.pump(&id) }.boxed()
        });
    }

    /// Checks the leader's conversation once it has looked busy for a while: a turn can end
    /// without its Stop hook.
    fn settle_later(self: &Arc<Self>, team_id: &str) {
        let key = format!("settle:{team_id}");
        // The one already planned is not pushed back.
        if self.lock().timers.contains_key(&key) {
            return;
        }
        let id = team_id.to_string();
        self.later(key, self.timing().leader_settle, move |teams| {
            async move {
                let Some(team) = teams.team(&id).filter(|team| !team.queue.is_empty()) else {
                    return;
                };
                let Ok(app) = teams.app() else { return };
                let quiet = teams.timing().settle_quiet;
                // One marked idle is announced as changed, which pumps the queue too.
                if app.claude.settle(&team.leader_id, quiet, false).await {
                    teams.pump(&id);
                } else if app.claude.status(&team.leader_id).is_some() {
                    teams.settle_later(&id);
                }
            }
            .boxed()
        });
    }

    async fn deliver_to_terminal(
        self: &Arc<Self>,
        team_id: String,
        items: Vec<QueueItem>,
        number: u64,
        version: u64,
        stopped: bool,
    ) {
        // Saved first, with what is being handed over at the head of the queue. A failed save
        // goes on as in `deliver`.
        self.save().await;
        let result = self
            .type_into_terminal(&team_id, &items, version, stopped)
            .await;
        let taken_up = {
            let mut state = self.lock();
            match state.delivering.get_mut(&team_id) {
                // Answered meanwhile: the hook said it was taken, or gave it back.
                Some(delivery) if delivery.number == number => match &result {
                    Ok(true) => {
                        delivery.sent = true;
                        true
                    }
                    _ => false,
                },
                _ => return,
            }
        };
        if taken_up {
            self.check_later(&team_id, number, self.timing().delivery_check);
            return self.changed(&team_id).await;
        }
        match result {
            // It started meanwhile: the report is typed into it.
            Ok(_) => {
                self.give_back(&team_id, false);
                self.changed(&team_id).await;
                self.pump_later(&team_id, self.timing().retry);
            }
            Err(error) => {
                tracing::warn!("team {team_id}: could not hand the leader a report: {error:#}");
                self.give_back(&team_id, true);
                self.changed(&team_id).await;
            }
        }
    }

    /// Puts the reports into the leader; false when it turned out to be started already.
    async fn type_into_terminal(
        self: &Arc<Self>,
        team_id: &str,
        items: &[QueueItem],
        version: u64,
        stopped: bool,
    ) -> anyhow::Result<bool> {
        let guard = super::children::Guard {
            team_id: team_id.to_string(),
            version,
        };
        guard.check(self)?;
        let team = self.require(team_id)?;
        let app = self.app()?;
        let leader = team.leader_id.clone();
        let way = {
            let catalog = app.team_catalog();
            let message =
                report::reports_message(&team, items, &|child| self.label(child, &catalog));
            match stopped {
                false => Way::Type(message),
                true => Way::Restart(self.restart_prompt(&team, items, &message)?),
            }
        };
        self.preset_guard(&team.workspace, Some(&leader))?;
        match way {
            Way::Type(message) => app.claude.send_app_message(&leader, &message).await?,
            Way::Restart(prompt) => {
                let cleared = app
                    .claude
                    .clear_start(&leader)
                    .await?
                    .ok_or_else(|| anyhow!("チームのリーダーではありません"))?;
                guard.check(self)?;
                let state = app.claude.status(&leader).map(|status| status.state);
                if state != Some(RunState::Stopped) {
                    return Ok(false);
                }
                app.claude
                    .restart_cleared(&leader, None, None, Some(&prompt), Some(cleared))?;
            }
        }
        Ok(true)
    }

    /// The reports go in a file, as a start's prompt is a command-line argument; the marks
    /// in the prompt still name them.
    fn restart_prompt(
        &self,
        team: &Team,
        items: &[QueueItem],
        message: &str,
    ) -> anyhow::Result<String> {
        let folder = self.team_folder(&team.id);
        std::fs::create_dir_all(&folder).context("チームのフォルダを作れません")?;
        let first = items
            .first()
            .map(|item| item.id.as_str())
            .unwrap_or_default();
        let file = folder.join(format!("report-{first}.md"));
        std::fs::write(&file, format!("{message}\n")).context("報告を書けません")?;
        let marks = items
            .iter()
            .map(|item| format!("{PREFIX} #{}", report::mark_of(item)))
            .collect::<Vec<_>>()
            .join(" ");
        Ok(format!(
            "{marks} A message from your team arrived while this session was stopped. Read this file and act on it: {}",
            file.display()
        ))
    }

    fn check_later(self: &Arc<Self>, team_id: &str, number: u64, delay: Duration) {
        let id = team_id.to_string();
        self.later(delivery_key(team_id), delay, move |teams| {
            async move { teams.check_delivery(&id, number).await }.boxed()
        });
    }

    /// Whether the leader started on a report. Else Enter is pressed once more and it gets
    /// longer (Claude Code can take a minute or more to take in a long paste, and an Enter
    /// pressed meanwhile waits for it); then the report is given back.
    async fn check_delivery(self: &Arc<Self>, team_id: &str, number: u64) {
        let Some(team) = self.team(team_id) else {
            return;
        };
        let Some((since, entered)) = self
            .lock()
            .delivering
            .get(team_id)
            .filter(|delivery| delivery.number == number)
            .map(|delivery| (delivery.since, delivery.entered))
        else {
            return;
        };
        let Ok(app) = self.app() else { return };
        let status = app.claude.status(&team.leader_id);
        let running = status.filter(|status| status.state == RunState::Running);
        if running.is_some_and(|status| status.activity != Activity::Idle) {
            return self.delivered(team_id);
        }
        if !entered && let Some(status) = running {
            if let Some(delivery) = self.lock().delivering.get_mut(team_id) {
                delivery.entered = true;
            }
            // The user typed since the paste: their words are in the box with the report,
            // so Enter is left to them.
            if status.user_input_ms <= since
                && let Err(error) = app.claude.press_enter(&team.leader_id)
            {
                tracing::warn!("team {team_id}: cannot press Enter in the leader: {error:#}");
            }
            return self.check_later(team_id, number, self.timing().delivery_give_up);
        }
        tracing::warn!("team {team_id}: the leader did not take a report");
        self.give_back(team_id, true);
        self.changed(team_id).await;
    }

    /// Ends the open delivery with its reports back at the head of the queue; `failed`
    /// waits for the user.
    fn give_back(&self, team_id: &str, failed: bool) {
        let mut state = self.lock();
        let Some(mut delivery) = state.delivering.remove(team_id) else {
            return;
        };
        if let Some(team) = state.team_mut(team_id) {
            delivery.items.append(&mut team.queue);
            team.queue = delivery.items;
            if failed {
                team.delivery_failed = true;
            }
        }
    }

    /// The leader took the open delivery.
    fn delivered(self: &Arc<Self>, team_id: &str) {
        {
            let mut state = self.lock();
            if state.delivering.remove(team_id).is_none() {
                return;
            }
            if let Some(team) = state.team_mut(team_id) {
                team.delivery_failed = false;
            }
        }
        self.cancel_timer(&delivery_key(team_id));
        // Saved now: a report the leader took must not go out again after a restart.
        self.save_soon();
        self.emit(team_id);
    }

    // ------------------------------------------------------------- what the terminal reports

    pub(super) async fn on_terminal(self: &Arc<Self>, report: TerminalReport) {
        match report {
            TerminalReport::Changed(summary) => self.on_leader_changed(&summary.id),
            TerminalReport::Removed(id) => self.on_task_removed(&id).await,
            TerminalReport::Hook { id, report } => {
                let Some(team_id) = self.terminal_led_by(&id) else {
                    return;
                };
                match report {
                    HookReport::Prompt { team_marks, .. } => {
                        self.on_leader_prompt(&team_id, &id, &team_marks).await;
                    }
                    HookReport::Stopped { error: Some(error) } => {
                        self.on_leader_failed(&team_id, &error).await;
                    }
                    HookReport::Stopped { error: None } => {}
                }
            }
        }
    }

    /// The team a Claude Code task leads now.
    fn terminal_led_by(&self, task_id: &str) -> Option<String> {
        self.lock()
            .teams
            .iter()
            .find(|team| team.leader_kind == LeaderKind::Terminal && team.leader_id == task_id)
            .map(|team| team.id.clone())
    }

    fn on_leader_changed(self: &Arc<Self>, task_id: &str) {
        let Some(team_id) = self.terminal_led_by(task_id) else {
            return;
        };
        // How it is now, not as this report said: reports queue up, and one from before
        // a delivery says nothing about it.
        let working = self
            .app()
            .ok()
            .and_then(|app| app.claude.status(task_id))
            .is_some_and(|status| {
                status.state == RunState::Running && status.activity != Activity::Idle
            });
        let sent = self
            .lock()
            .delivering
            .get(&team_id)
            .is_some_and(|delivery| delivery.sent);
        if working && sent {
            self.delivered(&team_id);
        } else {
            self.pump(&team_id);
        }
        self.emit(&team_id);
    }

    /// The leader took a prompt. One without the team's marks is the user's own. A report
    /// taken late is not sent again, and whatever was left in the input box has gone with
    /// this prompt, so reports that waited for a retry go on once this turn ends.
    async fn on_leader_prompt(self: &Arc<Self>, team_id: &str, task_id: &str, marks: &[String]) {
        if marks.is_empty() {
            self.user_wrote(task_id).await;
        }
        let carried = |item: &QueueItem| marks.contains(&report::mark_of(item));
        let open = self
            .lock()
            .delivering
            .get(team_id)
            .map(|delivery| delivery.items.iter().any(carried));
        match open {
            Some(true) => self.delivered(team_id),
            // It did not carry the report: offered again after this turn.
            Some(false) => {
                self.cancel_timer(&delivery_key(team_id));
                self.give_back(team_id, false);
            }
            None => {}
        }
        let changed = {
            let mut state = self.lock();
            let Some(team) = state.team_mut(team_id) else {
                return;
            };
            let before = team.queue.len();
            team.queue.retain(|item| !carried(item));
            let changed = team.queue.len() != before || team.delivery_failed || open == Some(false);
            if changed {
                team.delivery_failed = false;
            }
            changed
        };
        if changed {
            self.changed(team_id).await;
        }
    }

    /// A turn of the leader ended on an API error (its StopFailure hook).
    async fn on_leader_failed(self: &Arc<Self>, team_id: &str, error: &str) {
        if self.start_replacing_fallback(team_id, error) {
            self.lock().working_leaders.remove(team_id);
            return self.save().await;
        }
        self.note_fallback_failed(team_id, error, None);
        self.changed(team_id).await;
    }
}

fn delivery_key(team_id: &str) -> String {
    format!("delivery:{team_id}")
}
