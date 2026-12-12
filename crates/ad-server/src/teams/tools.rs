//! The leader's team tools (`agent-team`, ad-builtin-mcp): what each does and answers (the
//! old teams.js `#callTool` and below). The texts the leader reads are the old app's.

use std::path::Path;
use std::sync::{Arc, Weak};

use ad_builtin_mcp::{CallContext, ToolServer};
use ad_config::model_value::Harness;
use ad_config::settings::{CUSTOM_PROVIDER, TEAM_PROVIDERS, TeamModel, TeamSettings, same_tag};
use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use anyhow::{Context as _, anyhow, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

use super::children::{Guard, resume_key};
use super::model::{Ask, Child, ChildKind, Team};
use super::{RETIRED, Teams, now_ms, prompts, report, retired_message};

/// The last questions to the user a team keeps.
const ASKS_KEPT: usize = 20;
const ASK_LENGTH: usize = 2000;
const NAME_LENGTH: usize = 24;
const TITLE_LENGTH: usize = 80;
fn state_label(state: &str) -> &str {
    match state {
        "running" => "作業中",
        "idle" => "待機中",
        "approval" => "承認待ち",
        "error" => "エラー",
        "stopped" => "停止中",
        "closed" => "終了",
        "removed" => "削除済み",
        "resuming" => "再開待ち",
        other => other,
    }
}

/// A model list's value for a provider's model. A model the list does not offer is named
/// anyway: using it fails instead of running another one.
pub(super) fn model_value_in(catalog: &Value, provider: &str, model: &str) -> String {
    catalog["models"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["provider"] == provider && entry["id"] == model)
        .and_then(|entry| entry["value"].as_str())
        .map_or_else(
            || ad_config::model_value::model_value(provider, model),
            str::to_string,
        )
}

/// A model's reasoning levels; None when the list does not say.
pub(crate) fn levels_in(catalog: &Value, value: &str) -> Option<Vec<String>> {
    let levels = catalog["effortsByModel"].get(value)?.as_array()?;
    Some(
        levels
            .iter()
            .filter_map(|level| level["value"].as_str())
            .filter(|level| !level.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

pub(crate) fn effort_supported(effort: &str, levels: Option<&[String]>) -> bool {
    match levels {
        None => true,
        Some(levels) if effort.is_empty() => levels.is_empty(),
        Some(levels) => levels.iter().any(|level| level == effort),
    }
}

// ------------------------------------------------------------- how a leader gets the tools

struct TeamLeader {
    teams: Weak<Teams>,
    team_id: String,
}

#[async_trait]
impl ad_builtin_mcp::team::Leader for TeamLeader {
    async fn call(
        &self,
        tool: &str,
        arguments: Value,
        _cancel: CancellationToken,
    ) -> Result<String, String> {
        // A call goes on when its caller stops waiting: a child half started is not left.
        let teams = self.teams.upgrade().ok_or("アプリを終了しています")?;
        let (team_id, tool) = (self.team_id.clone(), tool.to_string());
        let call = tokio::spawn(async move { teams.lead_call(&team_id, &tool, arguments).await });
        match call.await {
            Ok(result) => result.map_err(|error| format!("{error:#}")),
            Err(error) => Err(format!("チームの操作が中断しました: {error}")),
        }
    }
}

/// The tool server of one leader.
pub(super) fn server(
    teams: Weak<Teams>,
    team_id: &str,
    instructions: Option<String>,
) -> Arc<dyn ToolServer> {
    let leader = Arc::new(TeamLeader {
        teams,
        team_id: team_id.to_string(),
    });
    Arc::new(ad_builtin_mcp::team::server(leader, instructions))
}

/// One team tool inside the app's own agent, under the name an MCP client would give it.
struct NativeTool {
    server: Arc<dyn ToolServer>,
    spec: ToolSpec,
    name: String,
}

#[async_trait]
impl Tool for NativeTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn execute(
        &self,
        _call_id: &str,
        arguments: Value,
        _ctx: &ToolContext,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        let context = CallContext { cancel };
        match self.server.call_tool(&self.name, arguments, context).await {
            Some(output) => output,
            None => ToolOutput::error("unknown tool"),
        }
    }
}

/// The team tools for a leader that is an ordinary task.
pub(super) fn native(teams: Weak<Teams>, team_id: &str) -> Vec<Arc<dyn Tool>> {
    let server = server(teams, team_id, None);
    ad_builtin_mcp::team::tool_defs()
        .into_iter()
        .map(|def| {
            let name = def.spec.name.clone();
            let mut spec = def.spec;
            spec.name = format!("mcp__{}__{name}", ad_builtin_mcp::team::SERVER_NAME);
            Arc::new(NativeTool {
                server: server.clone(),
                spec,
                name,
            }) as Arc<dyn Tool>
        })
        .collect()
}

// ------------------------------------------------------------- the calls

fn text_of(args: &Value, key: &str) -> String {
    match &args[key] {
        Value::String(text) => text.trim().to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The folder a spawn names for its child: absolute, there, and written the way the team's
/// own folder is. None when the leader gave none.
fn spawn_folder(args: &Value) -> anyhow::Result<Option<String>> {
    let Some(value) = args.get("folder").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let text = match value {
        Value::String(text) => text.trim(),
        _ => bail!("folder（作業フォルダー）は文字列で指定してください"),
    };
    if text.is_empty() {
        return Ok(None);
    }
    if !Path::new(text).is_absolute() {
        bail!("folder（作業フォルダー）は絶対パスで指定してください: {text}");
    }
    // Written the way the team's own folder is.
    let folder = crate::tasks::absolute_folder(text)?;
    Ok(Some(folder.to_string_lossy().into_owned()))
}

fn provider_list(providers: &[&str]) -> String {
    providers
        .iter()
        .map(|provider| format!("\"{provider}\""))
        .collect::<Vec<_>>()
        .join(" / ")
}

/// Which model the next child runs on: the one asked for, or the least used of those the
/// team allows.
fn choose(config: &TeamSettings, children: &[Child], args: &Value) -> anyhow::Result<TeamModel> {
    // A leader that started before the tiers were removed may still name one. It is
    // refused, so that work meant for a cheaper model does not go to another.
    if !args["tier"].is_null() {
        bail!("tier は指定できません。status で使えるモデルを確認してください");
    }
    // Omitting effort balances choices; explicit null selects a configured default.
    let effort_asked: Option<Option<&str>> = match args.get("effort") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(effort)) if !effort.is_empty() => Some(Some(effort)),
        Some(_) => bail!("effort の値が不正です"),
    };
    let model_asked = match &args["model"] {
        Value::Null => None,
        Value::String(model) if !model.is_empty() => Some(model.as_str()),
        _ => bail!("model の値が不正です"),
    };
    let tag_asked = match &args["tag"] {
        Value::Null => None,
        Value::String(tag) if tag.trim().is_empty() => None,
        Value::String(tag) => Some(tag.trim()),
        _ => bail!("tag の値が不正です"),
    };
    let provider = args["provider"]
        .as_str()
        .filter(|name| !name.is_empty() && *name != "auto");
    if let Some(name) = provider
        && !TEAM_PROVIDERS.contains(&name)
        && name != CUSTOM_PROVIDER
    {
        let mut known = TEAM_PROVIDERS.to_vec();
        known.push(CUSTOM_PROVIDER);
        bail!(
            "provider は {} のどれかで指定してください",
            provider_list(&known)
        );
    }
    if let Some(tag) = tag_asked
        && !config
            .models
            .iter()
            .any(|entry| same_tag(entry.tag.as_deref(), Some(tag)))
    {
        let mut tags: Vec<String> = Vec::new();
        for entry in &config.models {
            if let Some(known) = &entry.tag
                && !tags.iter().any(|seen| same_tag(Some(seen), Some(known)))
            {
                tags.push(known.clone());
            }
        }
        let known = if tags.is_empty() {
            "このチームにタグはありません。tag を省いてください。".to_string()
        } else {
            let tags: Vec<String> = tags.iter().map(|tag| format!("「{tag}」")).collect();
            format!("使えるタグ: {}", tags.join("、"))
        };
        bail!("タグ「{tag}」はチームにありません。{known}");
    }
    let mut candidates: Vec<&TeamModel> = config
        .models
        .iter()
        .filter(|entry| {
            provider.is_none_or(|name| entry.provider == name)
                && model_asked.is_none_or(|model| entry.model == model)
                && effort_asked.is_none_or(|effort| entry.effort.as_deref() == effort)
                && tag_asked.is_none_or(|tag| same_tag(entry.tag.as_deref(), Some(tag)))
        })
        .collect();
    if candidates.is_empty() {
        bail!(
            "指定されたモデルや推論レベルはチームで使えません。status で利用可能なモデルを確認してください。"
        );
    }
    // A job without a role goes to the choices without one, so that a role's instructions
    // reach only the work the leader gave that role. With every choice tagged, it goes to
    // any of them, as before tags.
    if tag_asked.is_none() && candidates.iter().any(|entry| entry.tag.is_none()) {
        candidates.retain(|entry| entry.tag.is_none());
    }
    if model_asked.is_some()
        && provider.is_none()
        && candidates
            .iter()
            .any(|entry| entry.provider != candidates[0].provider)
    {
        bail!("同じモデル名が複数のプロバイダーにあります。provider も指定してください");
    }
    // Closed children still count.
    let used = |entry: &TeamModel| {
        children
            .iter()
            .filter(|child| {
                entry.same_slot(
                    &child.provider,
                    &child.model,
                    child.effort.as_deref(),
                    child.tag.as_deref(),
                )
            })
            .count()
    };
    candidates
        .into_iter()
        .min_by_key(|entry| used(entry))
        .cloned()
        .context("使えるモデルがありません")
}

/// What runs a child of a custom model: the task of its orchestrator's harness. An
/// Antigravity orchestrator would need the worker's MCP server for one run, which a child's
/// headless `agy` cannot be given without changing the user's own AGY settings.
fn custom_kind(app: &crate::app::App, id: &str) -> anyhow::Result<ChildKind> {
    let settings = app.backend.settings.get();
    let value = format!("{}{id}", ad_config::model_value::CUSTOM_PREFIX);
    let custom = settings.custom_model(&value).context(
        "このカスタムモデルは削除されています。チームの設定で子のモデルを選び直してください",
    )?;
    Ok(
        match ad_config::model_value::harness_of(&custom.orchestrator) {
            Some(Harness::App) => ChildKind::Thread,
            Some(Harness::Codex(_)) => ChildKind::Codex,
            Some(Harness::Claude(_)) => ChildKind::Agent,
            Some(Harness::Agy(_)) | None => bail!(
                "カスタムモデル「{}」は指揮役が Antigravity のため、チームの子にできません",
                custom.name
            ),
        },
    )
}

/// A child starts, or starts again, only where a place is free: closed children do not
/// count.
fn check_room(team: &Team) -> anyhow::Result<()> {
    let max = team.settings().max_children;
    let open = team.children.iter().filter(|child| !child.closed).count();
    if open >= max as usize {
        bail!(
            "開いている子が上限（{max} 人）です。合格した子を close するか、空きを待ってください。"
        );
    }
    Ok(())
}

fn child_name(team: &mut Team, wanted: &str) -> anyhow::Result<String> {
    let taken = |team: &Team, name: &str| {
        let lower = name.to_lowercase();
        team.children
            .iter()
            .any(|child| child.name.to_lowercase() == lower)
    };
    if !wanted.trim().is_empty() {
        let name: String = prompts::one_line(wanted)
            .chars()
            .take(NAME_LENGTH)
            .collect();
        if taken(team, &name) {
            bail!(
                "「{name}」という名前の子はもういます。別の名前にするか、その子に send してください。"
            );
        }
        return Ok(name);
    }
    loop {
        team.seq += 1;
        let name = format!("子{}", team.seq);
        if !taken(team, &name) {
            return Ok(name);
        }
    }
}

fn when(at: u64) -> String {
    chrono::DateTime::from_timestamp_millis(at as i64)
        .map(|time| {
            time.with_timezone(&chrono::Local)
                .format("%Y/%-m/%-d %-H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

impl Teams {
    /// One call of a leader's tool.
    pub(crate) async fn lead_call(
        self: &Arc<Self>,
        team_id: &str,
        tool: &str,
        arguments: Value,
    ) -> anyhow::Result<String> {
        let team = self.require(team_id)?;
        if team.is_retired_eco() {
            bail!(super::RETIRED_ECO);
        }
        let args = if arguments.is_object() {
            arguments
        } else {
            json!({})
        };
        let guard = self.guard_of(&team);
        let result = match tool {
            "spawn" => self.spawn_child(team_id, &args, &guard).await,
            "send" => self.send_child(team_id, &args, &guard).await,
            "wait" => self.wait_tool(team_id, &args),
            "status" => self.status_tool(team_id),
            "read_report" => self.read_report(team_id, &args).await,
            "approve" => self.approve_tool(team_id, &args).await,
            "ask_user" => self.ask_user(team_id, &args).await,
            "close" => self.close_child(team_id, &args).await,
            _ => Err(anyhow!("unknown tool: {tool}")),
        }?;
        // New work the leader hands out after the user's stop lets goal rounds go on again.
        let resumed = matches!(tool, "spawn" | "send")
            && self
                .lock()
                .team_mut(team_id)
                .filter(|team| team.stopped && team.stop_version == guard.version)
                .map(|team| team.stopped = false)
                .is_some();
        if resumed {
            self.save().await;
        }
        Ok(result)
    }

    /// The child a call names.
    fn named(&self, team_id: &str, reference: &Value) -> anyhow::Result<Child> {
        let said = reference.as_str().unwrap_or_default().trim().to_string();
        if said.is_empty() {
            bail!("child（子の名前）を指定してください");
        }
        let key = said.to_lowercase();
        let state = self.lock();
        let team = state.team(team_id).context(super::NOT_FOUND)?;
        let Some(child) = team
            .children
            .iter()
            .find(|child| child.name.to_lowercase() == key || child.id == key)
        else {
            let names: Vec<String> = team
                .children
                .iter()
                .map(|child| format!("「{}」", child.name))
                .collect();
            let known = if names.is_empty() {
                "まだ子はいません。".to_string()
            } else {
                format!("いる子: {}", names.join("、"))
            };
            bail!("子「{said}」はいません。{known}");
        };
        if state.removing_children.contains(&child.id) {
            bail!("子「{}」は削除中です", child.name);
        }
        Ok(child.clone())
    }

    async fn spawn_child(
        self: &Arc<Self>,
        team_id: &str,
        args: &Value,
        guard: &Guard,
    ) -> anyhow::Result<String> {
        let team = self.require(team_id)?;
        // A team saved with a retired provider is not handed its work under another one.
        if let Some(retired) = team.settings().retired_in_use().first() {
            bail!(retired_message(retired));
        }
        let title: String = prompts::one_line(&text_of(args, "title"))
            .chars()
            .take(TITLE_LENGTH)
            .collect();
        let task = text_of(args, "task");
        if title.is_empty() {
            bail!("title（業務のタイトル）を指定してください");
        }
        if task.is_empty() {
            bail!("task（依頼の本文）を指定してください");
        }
        // A folder the leader names is checked before the child takes any place.
        let folder = spawn_folder(args)?;
        let app = self.app()?;
        if app.gp.runner.cached_models().is_empty()
            && team
                .settings()
                .models
                .iter()
                .any(|choice| choice.provider == "codex")
        {
            // Failing here only leaves the list empty, which the check below reports.
            let _ = app.gp.runner.models(false).await;
        }
        let catalog = app.team_catalog();
        let hidden = app.backend.settings.get().model_visibility.clone();
        guard.check(self)?;
        let now = now_ms();
        // The child takes its place in one step, so that spawns side by side see each other.
        let child = {
            let mut state = self.lock();
            let team = state.team_mut(team_id).context(super::NOT_FOUND)?;
            let config = team.settings();
            let choice = choose(&config, &team.children, args)?;
            if choice.provider == "codex" {
                let value = format!("codex:{}", choice.model);
                let listed = catalog["models"].as_array().is_some_and(|models| {
                    models.iter().any(|entry| entry["value"] == value.as_str())
                });
                if !listed {
                    bail!(
                        "選択したモデルは現在のCodexアカウントで利用できません。Codexの子モデルを選び直してください"
                    );
                }
                if hidden.get(&value) == Some(&false) {
                    bail!("Codexの子モデルが非表示です。設定で表示するか、選び直してください");
                }
                if let Some(effort) = &choice.effort
                    && !effort_supported(effort, levels_in(&catalog, &value).as_deref())
                {
                    bail!("Codexの子の推論レベルを選び直してください");
                }
            }
            // Only the models of the user's plan, as `agy models` listed them, run.
            if choice.provider == "agy"
                && let Some(why) = app.agy.unusable(&choice.model)
            {
                bail!(why);
            }
            let kind = match choice.provider.as_str() {
                // Antigravity runs on the same headless runner as Claude Code.
                "claude" | "agy" => ChildKind::Agent,
                "codex" => ChildKind::Codex,
                CUSTOM_PROVIDER => custom_kind(&app, &choice.model)?,
                _ => ChildKind::Thread,
            };
            check_room(team)?;
            let name = child_name(team, &text_of(args, "name"))?;
            let child = Child {
                id: uuid::Uuid::new_v4().to_string(),
                name,
                title,
                provider: choice.provider,
                model: choice.model,
                effort: choice.effort,
                tag: choice.tag,
                kind,
                task_id: None,
                created_at: now,
                updated_at: now,
                closed: false,
                awaiting: true,
                pending: Vec::new(),
                followups: Vec::new(),
                reports: Vec::new(),
                folder,
                tools: args["tools"] == json!(true),
                resumed: false,
                extra: Default::default(),
            };
            team.children.push(child.clone());
            child
        };
        self.emit(team_id);
        if let Err(error) = self.start_task(team_id, &child.id, &task, guard).await {
            // As for a removed child: the grants its start made (image generation, a custom
            // model's worker) would otherwise stay valid with nothing to revoke them.
            self.forget_child(team_id, &child.id);
            // Another call may have saved this unfinished child already.
            self.changed(team_id).await;
            return Err(error);
        }
        if let Some(team) = self.lock().team_mut(team_id) {
            team.updated_at = now;
        }
        self.changed(team_id).await;
        let label = self.label(&child, &catalog);
        Ok(format!(
            "子「{}」を起動しました（{label}）。終わると報告がこの会話に届きます。ほかに任せる作業がなければ、ターンを終えて待ってください。",
            child.name
        ))
    }

    pub(super) async fn send_child(
        self: &Arc<Self>,
        team_id: &str,
        args: &Value,
        guard: &Guard,
    ) -> anyhow::Result<String> {
        let child = self.named(team_id, &args["child"])?;
        // A retired child's saved task would still run on its retired provider.
        if RETIRED.contains(&child.provider.as_str()) {
            bail!(retired_message(&child.provider));
        }
        let text = text_of(args, "message");
        if text.is_empty() {
            bail!("message（子に送る内容）を指定してください");
        }
        if args["fresh"] == json!(true) {
            return self.send_fresh(team_id, &child, &text, guard).await;
        }
        let was_closed = {
            let mut state = self.lock();
            let team = state.team_mut(team_id).context(super::NOT_FOUND)?;
            // A closed child takes a place again. Read under this lock, not from `child`: a
            // close or a spawn in the same response may have run since.
            let was_closed = team
                .child_mut(&child.id)
                .context("この子は見つかりません")?
                .closed;
            if was_closed {
                check_room(team)?;
            }
            let entry = team
                .child_mut(&child.id)
                .context("この子は見つかりません")?;
            entry.closed = false;
            entry.awaiting = true;
            entry.resumed = false;
            entry.updated_at = now_ms();
            was_closed
        };
        let body = format!("[リーダーから]\n{text}");
        let how = match self.hand(team_id, &child.id, &body, guard).await {
            Ok(how) => how,
            Err(error) => {
                if let Some(entry) = self.lock().child_mut(team_id, &child.id) {
                    entry.awaiting = false;
                    entry.closed = was_closed;
                }
                self.changed(team_id).await;
                return Err(error);
            }
        };
        // The turn may have ended while the message was handed over, with nothing left to
        // send it then.
        self.flush_child(team_id, &child.id).await;
        self.changed(team_id).await;
        Ok(format!(
            "子「{}」に{how}。報告が届くまで、ターンを終えて待ってください。",
            child.name
        ))
    }

    /// The child starts over in a new conversation on the message: what it carried is
    /// dropped.
    async fn send_fresh(
        self: &Arc<Self>,
        team_id: &str,
        child: &Child,
        text: &str,
        guard: &Guard,
    ) -> anyhow::Result<String> {
        if self.child_state(child) == "approval" {
            bail!(
                "子「{}」は承認待ちです。approve で答えてから fresh で送ってください。",
                child.name
            );
        }
        if self.child_busy(child) {
            bail!(
                "子「{}」は作業中です。fresh で送るのは、作業が終わってからにしてください。",
                child.name
            );
        }
        let (was_closed, was_awaiting) = {
            let mut state = self.lock();
            let team = state.team_mut(team_id).context(super::NOT_FOUND)?;
            // Read under this lock, as in `send_child`.
            let entry = team
                .child_mut(&child.id)
                .context("この子は見つかりません")?;
            let was = (entry.closed, entry.awaiting);
            if was.0 {
                check_room(team)?;
            }
            // Set before the new turn starts: it reports as the leader's work however soon
            // it ends.
            let entry = team
                .child_mut(&child.id)
                .context("この子は見つかりません")?;
            entry.closed = false;
            entry.awaiting = true;
            was
        };
        if let Err(error) = self.start_task(team_id, &child.id, text, guard).await {
            if let Some(entry) = self.lock().child_mut(team_id, &child.id) {
                entry.closed = was_closed;
                entry.awaiting = was_awaiting;
            }
            self.changed(team_id).await;
            return Err(error);
        }
        self.cancel_timer(&resume_key(&child.id));
        if let Some(entry) = self.lock().child_mut(team_id, &child.id) {
            entry.resumed = false;
            entry.pending.clear();
            entry.followups.clear();
            entry.updated_at = now_ms();
        }
        self.changed(team_id).await;
        Ok(format!(
            "子「{}」を新しい会話で始めました。報告が届くまで、ターンを終えて待ってください。",
            child.name
        ))
    }

    /// Whether the leader's goal waits: reports and the user's decisions come first.
    pub(super) fn goal_waiting(&self, team: &Team) -> bool {
        if team.stopped || team.asks.iter().any(|ask| !ask.done) {
            return true;
        }
        // Reports and approvals must not starve behind independent goal rounds.
        if !team.queue.is_empty() {
            return true;
        }
        if self.lock().working_leaders.contains(&team.id) {
            return false;
        }
        team.children
            .iter()
            .any(|child| !child.closed && (child.awaiting || self.child_busy(child)))
    }

    fn wait_tool(&self, team_id: &str, args: &Value) -> anyhow::Result<String> {
        if !matches!(args.get("waiting"), None | Some(Value::Bool(_))) {
            bail!("waiting は真偽値で指定してください");
        }
        let work_on = args["waiting"] == json!(false);
        {
            let mut state = self.lock();
            if work_on {
                state.working_leaders.insert(team_id.to_string());
            } else {
                state.working_leaders.remove(team_id);
            }
        }
        let team = self.require(team_id)?;
        let reply = if team.stopped {
            "ユーザーの停止後です。自動継続は再開しません。新たな依頼があるまで待ってください。"
        } else if team.asks.iter().any(|ask| !ask.done) {
            "ユーザーの回答待ちです。ターンを終えてください。報告の受信だけでは回答済みにしません。"
        } else if !team.queue.is_empty() {
            "未配送の報告があります。ターンを終えて受け取るか read_report で確認してください。"
        } else if self.goal_waiting(&team) {
            "報告待ちに入りました。ターンを終えてください。目標は保持し、自動goal roundは起こしません。"
        } else if work_on {
            "独立した作業の自動継続を許可しました。報告・承認要求が届くか、wait() で待機に戻るまで有効です。"
        } else {
            "待つ対象はありません。必要な作業や最終確認を進めてください。ユーザーの判断が要る場合は ask_user を使ってください。"
        };
        Ok(reply.to_string())
    }

    fn status_tool(&self, team_id: &str) -> anyhow::Result<String> {
        let team = self.require(team_id)?;
        let config = team.settings();
        let catalog = self.app()?.team_catalog();
        let open = team.children.iter().filter(|child| !child.closed).count();
        let mut lines = vec![
            format!(
                "開いている子: {open} / {} 人。リーダーへの報告待ち: {} 件。",
                config.max_children,
                team.queue.len()
            ),
            "使えるモデル:".to_string(),
        ];
        lines.extend(prompts::model_lines(&config, &catalog));
        if team.children.is_empty() {
            lines.push("子はまだいません。".into());
        }
        for child in &team.children {
            let unsent = match child.pending.len() {
                0 => String::new(),
                count => format!("・未送信の指示 {count} 件"),
            };
            // Where it works, when that is not the team's own folder.
            let elsewhere = match child.folder.as_deref() {
                Some(folder) if !crate::presets::same_folder(folder, &team.workspace) => {
                    format!("・フォルダー {folder}")
                }
                _ => String::new(),
            };
            lines.push(format!(
                "- {} [{}] {} — {}（報告 {} 件{unsent}）{elsewhere}",
                child.name,
                state_label(self.child_state(child)),
                self.label(child, &catalog),
                child.title,
                child.reports.len()
            ));
        }
        Ok(lines.join("\n"))
    }

    /// A child's latest retained report, with its earlier ones still waiting for the
    /// leader: those read here are not handed to it again.
    async fn read_report(self: &Arc<Self>, team_id: &str, args: &Value) -> anyhow::Result<String> {
        let child = self.named(team_id, &args["child"])?;
        let Some(latest) = child.reports.last() else {
            return Ok(format!("子「{}」からの報告はまだありません。", child.name));
        };
        let waiting: Vec<_> = {
            let mut state = self.lock();
            let team = state.team_mut(team_id).context(super::NOT_FOUND)?;
            let theirs = |item: &super::model::QueueItem| {
                item.child_id.as_deref() == Some(child.id.as_str()) && item.kind != "approval"
            };
            let waiting = team
                .queue
                .iter()
                .filter(|item| theirs(item))
                .cloned()
                .collect();
            team.queue.retain(|item| !theirs(item));
            waiting
        };
        // An evicted report has only its queued text left; its recovery is not promised.
        let mut used = vec![false; child.reports.len()];
        let mut shown: Vec<(u64, String)> = Vec::new();
        for item in &waiting {
            let kept =
                (0..child.reports.len()).find(|&at| !used[at] && child.reports[at].at == item.at);
            match kept {
                Some(at) => {
                    used[at] = true;
                    shown.push((item.at, report::kept_text(&child.reports[at])));
                }
                None => shown.push((item.at, report::queued_text(item))),
            }
        }
        if !used[child.reports.len() - 1] {
            shown.push((latest.at, report::kept_text(latest)));
        }
        shown.sort_by_key(|(at, _)| *at);
        if !waiting.is_empty() {
            self.changed(team_id).await;
        }
        let total = child.reports.len();
        if shown.len() == 1 {
            return Ok(format!(
                "子「{}」の最新の報告（{}・全 {total} 件）\n---\n{}",
                child.name,
                when(latest.at),
                shown[0].1
            ));
        }
        let mut lines = vec![format!(
            "子「{}」の、まだ届いていなかった報告 {} 件（古い順・全 {total} 件）。ここで読んだものは、あとから届きません。",
            child.name,
            shown.len()
        )];
        for (index, (at, text)) in shown.iter().enumerate() {
            lines.push(format!(
                "--- {}/{}（{}）\n{text}",
                index + 1,
                shown.len(),
                when(*at)
            ));
        }
        Ok(lines.join("\n"))
    }

    async fn approve_tool(self: &Arc<Self>, team_id: &str, args: &Value) -> anyhow::Result<String> {
        let child = self.named(team_id, &args["child"])?;
        let Some(allow) = args["allow"].as_bool() else {
            bail!("allow（許可するなら true、拒否するなら false）を指定してください");
        };
        // The reason of a denial goes to the child as its next message: an answer to an
        // approval has no room for it.
        let reason = text_of(args, "message");
        let name = &child.name;
        let team = self.require(team_id)?;
        let guard = self.guard_of(&team);
        // Older leaders could send a denial's reason to a Claude child, which reports
        // blocked actions instead of asking. Never forward a decision that names an ID.
        if args.get("approval_id").is_none()
            && child.kind == ChildKind::Agent
            && !child.closed
            && !allow
            && !reason.is_empty()
        {
            let message = format!("承認が要る操作は許可しません。理由: {reason}");
            self.send_child(
                team_id,
                &json!({ "child": name, "message": message }),
                &guard,
            )
            .await?;
            return Ok(format!(
                "子「{name}」が待っている承認はありません。拒否の理由は子に送りました。"
            ));
        }
        // The user may have answered in the panel while the leader was deciding.
        // The same child may now be asking about a different operation.
        let id = args["approval_id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("この操作の承認通知にある approval_id を指定してください")?;
        let tool = self
            .lock()
            .approvals
            .iter()
            .find(|a| a.team_id == team_id && a.child_id == child.id && a.id == id)
            .map(|a| a.tool.clone())
            .with_context(|| {
                format!("子「{name}」は指定された approval_id の承認を待っていません")
            })?;
        self.settle(id, allow).await?;
        if allow || reason.is_empty() {
            let did = if allow { "許可" } else { "拒否" };
            return Ok(format!("子「{name}」の「{tool}」を{did}しました。"));
        }
        let message = format!("「{tool}」の承認を拒否しました。理由: {reason}");
        self.send_child(
            team_id,
            &json!({ "child": name, "message": message }),
            &guard,
        )
        .await?;
        Ok(format!(
            "子「{name}」の「{tool}」を拒否しました。理由は子に送りました。"
        ))
    }

    async fn ask_user(self: &Arc<Self>, team_id: &str, args: &Value) -> anyhow::Result<String> {
        let text = text_of(args, "message");
        if text.is_empty() {
            bail!("message（ユーザーに確認したいこと）を指定してください");
        }
        let about = match &args["child"] {
            Value::Null => None,
            Value::String(name) if name.trim().is_empty() => None,
            reference => Some(self.named(team_id, reference)?.id),
        };
        let text = prompts::clip(&text, ASK_LENGTH);
        {
            let mut state = self.lock();
            let team = state.team_mut(team_id).context(super::NOT_FOUND)?;
            team.asks.push(Ask {
                id: uuid::Uuid::new_v4().to_string(),
                at: now_ms(),
                text: text.clone(),
                child_id: about,
                done: false,
            });
            let extra = team.asks.len().saturating_sub(ASKS_KEPT);
            team.asks.drain(..extra);
        }
        self.changed(team_id).await;
        self.tell_user(team_id, "team-ask", &text);
        Ok(
            "ユーザーに知らせました。返事はこの会話に届きます。ターンを終えて待ってください。"
                .into(),
        )
    }

    async fn close_child(self: &Arc<Self>, team_id: &str, args: &Value) -> anyhow::Result<String> {
        let child = self.named(team_id, &args["child"])?;
        self.cancel_timer(&resume_key(&child.id));
        let approvals: Vec<String> = {
            let mut state = self.lock();
            if let Some(entry) = state.child_mut(team_id, &child.id) {
                entry.closed = true;
                entry.awaiting = false;
                // Nothing waiting starts it again once its turn ends.
                entry.pending.clear();
                entry.followups.clear();
                entry.updated_at = now_ms();
            }
            state
                .approvals
                .iter()
                .filter(|approval| approval.child_id == child.id)
                .map(|approval| approval.id.clone())
                .collect()
        };
        for approval in approvals {
            if let Err(error) = self.settle(&approval, false).await {
                tracing::warn!("cannot answer a closed child's request: {error:#}");
            }
        }
        // A child still starting is stopped by its start, which sees it closed.
        if let Some(task) = &child.task_id
            && self.task_running(child.kind, task)
        {
            self.stop_task(child.kind, task).await?;
        }
        self.changed(team_id).await;
        Ok(format!(
            "子「{}」を終了しました。同じ範囲の作業は、あとから send で頼めます（会話を引き継いで再開します）。",
            child.name
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn child(choice: &TeamModel) -> Child {
        serde_json::from_value(json!({
            "id": uuid::Uuid::new_v4().to_string(), "name": "x", "provider": choice.provider,
            "model": choice.model, "effort": choice.effort, "tag": choice.tag, "kind": "thread",
        }))
        .unwrap()
    }

    #[test]
    fn spawn_balances_the_choices_unless_one_is_named() {
        let config = TeamSettings::from_saved(&json!({ "models": [
            { "provider": "gpt", "model": "gpt-6-luna", "effort": "low" },
            { "provider": "gpt", "model": "gpt-6.1-sol", "effort": "high" },
            { "provider": "gpt", "model": "gpt-6.1-sol", "effort": null },
            { "provider": "claude", "model": "haiku", "effort": null },
        ] }));
        let mut children = Vec::new();
        let mut picked = Vec::new();
        for _ in 0..5 {
            let choice = choose(&config, &children, &json!({})).unwrap();
            children.push(child(&choice));
            picked.push((choice.model, choice.effort));
        }
        let expected = [
            ("gpt-6-luna", Some("low")),
            ("gpt-6.1-sol", Some("high")),
            ("gpt-6.1-sol", None),
            ("haiku", None),
            ("gpt-6-luna", Some("low")),
        ];
        assert_eq!(
            picked,
            expected.map(|(model, effort)| (model.to_string(), effort.map(str::to_string)))
        );
        let named = choose(
            &config,
            &children,
            &json!({ "model": "gpt-6.1-sol", "effort": null }),
        )
        .unwrap();
        assert_eq!(named.effort, None);
        let named = choose(&config, &children, &json!({ "provider": "claude" })).unwrap();
        assert_eq!(named.model, "haiku");
        for wrong in [
            json!({ "tier": "low" }),
            json!({ "provider": "deepseek" }),
            json!({ "provider": "nobody" }),
            json!({ "model": "gpt-5" }),
            json!({ "model": "haiku", "effort": "high" }),
            json!({ "effort": 3 }),
        ] {
            assert!(choose(&config, &children, &wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn spawn_picks_a_role_by_its_tag_and_leaves_roles_out_otherwise() {
        let config = TeamSettings::from_saved(&json!({ "models": [
            { "provider": "claude", "model": "sonnet", "effort": null, "tag": "実装" },
            { "provider": "claude", "model": "sonnet", "effort": null, "tag": "Review", "harness": "直さず指摘だけ" },
            { "provider": "claude", "model": "haiku", "effort": null },
        ] }));
        let mut children = Vec::new();
        for _ in 0..2 {
            let choice = choose(&config, &children, &json!({})).unwrap();
            assert_eq!(
                (choice.model.as_str(), choice.tag.as_deref()),
                ("haiku", None)
            );
            children.push(child(&choice));
        }
        let review = choose(&config, &children, &json!({ "tag": "review" })).unwrap();
        assert_eq!(review.tag.as_deref(), Some("Review"));
        assert_eq!(review.harness.as_deref(), Some("直さず指摘だけ"));
        children.push(child(&review));
        // The same model under another role is counted apart.
        let build = choose(
            &config,
            &children,
            &json!({ "tag": "実装", "model": "sonnet" }),
        )
        .unwrap();
        assert_eq!(build.tag.as_deref(), Some("実装"));
        let missing = choose(&config, &children, &json!({ "tag": "企画" })).unwrap_err();
        assert!(
            missing.to_string().contains("「実装」、「Review」"),
            "{missing}"
        );
        assert!(
            choose(
                &config,
                &children,
                &json!({ "tag": "実装", "model": "haiku" })
            )
            .is_err()
        );
        assert!(choose(&config, &children, &json!({ "tag": 1 })).is_err());

        // A team whose choices all have a role still starts children without one named.
        let all_tagged = TeamSettings::from_saved(&json!({ "models": [
            { "provider": "claude", "model": "sonnet", "effort": null, "tag": "実装" },
        ] }));
        let choice = choose(&all_tagged, &[], &json!({})).unwrap();
        assert_eq!(choice.tag.as_deref(), Some("実装"));
    }

    #[test]
    fn a_spawn_folder_is_an_existing_absolute_folder_or_none() {
        let root = std::env::temp_dir().join(format!("ad-spawn-folder-{}", uuid::Uuid::new_v4()));
        let folder = root.join("task-copy");
        std::fs::create_dir_all(&folder).unwrap();
        // Spelled with a trailing separator, as a leader may copy it.
        let written = format!("{}{}", folder.display(), std::path::MAIN_SEPARATOR);
        let expected: PathBuf = std::path::absolute(&folder).unwrap().components().collect();
        assert_eq!(
            spawn_folder(&json!({ "folder": written })).unwrap(),
            Some(expected.to_string_lossy().into_owned())
        );
        // No folder given: the child works in the team's folder, as before.
        assert_eq!(spawn_folder(&json!({})).unwrap(), None);
        assert_eq!(spawn_folder(&json!({ "folder": "  " })).unwrap(), None);
        assert_eq!(spawn_folder(&json!({ "folder": null })).unwrap(), None);
        // Only an absolute path of a folder that is there.
        let relative = spawn_folder(&json!({ "folder": "task-copy" })).unwrap_err();
        assert!(relative.to_string().contains("絶対パス"), "{relative}");
        let missing = spawn_folder(&json!({ "folder": root.join("gone").display().to_string() }))
            .unwrap_err();
        assert!(
            missing.to_string().contains("フォルダが見つかりません"),
            "{missing}"
        );
        let file = root.join("file.txt");
        std::fs::write(&file, "x").unwrap();
        let not_a_folder =
            spawn_folder(&json!({ "folder": file.display().to_string() })).unwrap_err();
        assert!(
            not_a_folder.to_string().contains("フォルダではありません"),
            "{not_a_folder}"
        );
        assert!(spawn_folder(&json!({ "folder": 3 })).is_err());
        std::fs::remove_dir_all(&root).ok();
    }

    /// The spellings a leader may copy from a shell: the verbatim prefix and `/`.
    #[cfg(windows)]
    #[test]
    fn a_spawn_folder_loses_the_verbatim_prefix_and_takes_backslashes() {
        let root = std::env::temp_dir().join(format!("ad-spawn-verbatim-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("task-copy")).unwrap();
        let expected = root.join("task-copy").to_string_lossy().into_owned();
        let verbatim = format!(r"\\?\{expected}");
        assert_eq!(
            spawn_folder(&json!({ "folder": verbatim })).unwrap(),
            Some(expected.clone()),
            "{verbatim}"
        );
        let slashed = expected.replace('\\', "/");
        assert_eq!(
            spawn_folder(&json!({ "folder": slashed })).unwrap(),
            Some(expected.clone())
        );
        // The case is kept as the leader wrote it; only the way it is spelled is normalized.
        let upper = expected.to_uppercase();
        assert_eq!(
            spawn_folder(&json!({ "folder": upper })).unwrap(),
            Some(upper.clone())
        );
        std::fs::remove_dir_all(&root).ok();
    }
}
