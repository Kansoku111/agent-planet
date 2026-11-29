//! A used up usage limit in a Claude Code task (the old terminals.js and
//! handoffClaudeToThread of normal-fallback-handoff.js), and the Claude Code tasks a switch
//! from an ordinary task makes (tasks/handoff.rs).

use std::path::Path;
use std::sync::{Arc, Weak};

use ad_claude::manager::{LimitedTurn, NewTask, SwitchTarget};
use ad_claude::usage_limit::prompt_hash;
use ad_config::Accounts;
use ad_config::settings::FallbackRoute;
use anyhow::{Context as _, bail};
use futures::future::BoxFuture;
use serde_json::{Value, json};

use crate::app::App;
use crate::gp;
use crate::tasks::{self, ClaudeTarget, ClaudeTargets, Guard};

/// Permission modes that allow at least as much as the read-only task the work goes to.
/// Plan mode is not one: the plan would be lost.
const HANDED_MODES: [&str; 5] = [
    "default",
    "acceptEdits",
    "bypassPermissions",
    "dontAsk",
    "delegate",
];

/// Names Claude Code takes for a model whichever one it maps them to.
const ALIASES: [&str; 3] = ["opus", "sonnet", "haiku"];

const PROMPT: &str = "[Agent Desk 利用上限フォールバック] Claude Codeから切り替わりました。会話は抜粋です。安全のため読み取り専用で続けます。変更済みファイルを確認し、実行済みまたは完了が不明な外部操作を繰り返さないでください。書き込みが必要な場合は利用者に確認してください。";

/// Moves a Claude Code task's work after the limit stopped `turn`. A failure is shown on
/// the task.
pub fn spawn(app: Arc<App>, id: String, turn: LimitedTurn) {
    tokio::spawn(async move {
        let failed = hand_to_thread(&app, &id, &turn).await.err();
        let failed = failed.map(|error| {
            tracing::info!("terminal {id}: no switch after the usage limit: {error:#}");
            format!("{error:#}")
        });
        app.claude.end_switch(&id, turn.ticket, failed.as_deref());
    });
}

/// `Ok` without a switch: no route the user listed applies.
async fn hand_to_thread(app: &Arc<App>, id: &str, turn: &LimitedTurn) -> anyhow::Result<()> {
    let claude = &app.claude;
    let routes: Vec<FallbackRoute> =
        serde_json::from_value(turn.routes.clone()).unwrap_or_default();
    let current = format!("claude:{}", turn.model.as_deref().unwrap_or_default());
    let Some(route) = tasks::choose_route(&routes, &current) else {
        return Ok(());
    };
    let check = || claude.check_switch(id, turn.ticket);
    check()?;
    let mode = turn.permission_mode.as_deref().unwrap_or_default();
    if !HANDED_MODES.contains(&mode) {
        bail!("Claude Codeの権限・Plan状態を安全に引き継げません");
    }
    let hash = turn
        .prompt_hash
        .as_deref()
        .filter(|hash| hash.len() == 64 && hash.chars().all(|ch| ch.is_ascii_hexdigit()))
        .context("直前の依頼を確認できません")?;
    app.tasks.check_fallback_model(route)?;
    let (snapshot, _) = claude.conversation(id, None, 0, None).await?;
    check()?;
    let turns: Vec<Value> = snapshot
        .turns
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()?;
    let last = turns
        .last()
        .and_then(|turn| turn["user"]["text"].as_str())
        .unwrap_or_default();
    if prompt_hash(last) != hash {
        bail!("直前の依頼を履歴で確認できません。会話を確認してから続けてください");
    }
    if last.is_empty() || tasks::has_goal_history(&turns) {
        bail!("直前の依頼またはゴールの状態を引き継げません");
    }
    let pictured = turns.iter().any(|turn| {
        let user = &turn["user"];
        user["text"]
            .as_str()
            .is_some_and(|text| text.contains("[画像]"))
            || user["images"].as_array().is_some_and(|i| !i.is_empty())
    });
    if pictured {
        bail!("画像を含むClaude Codeの会話を自動で引き継げません");
    }
    let history = tasks::carryover_text(&turns);
    if history.is_empty() {
        bail!("会話を引き継げないため切り替えを中止しました");
    }
    check()?;
    app.tasks.check_fallback_model(route)?;
    check()?;
    let from = json!({ "kind": "terminal", "id": id });
    let target = app
        .tasks
        .create_fallback(&turn.workspace, route, from)
        .await?;
    let mut committing = false;
    let handed: anyhow::Result<()> = async {
        check()?;
        // From here the target is kept whatever fails.
        committing = true;
        let to = json!({ "kind": "thread", "id": target });
        claude.retire_for_switch(id, turn.ticket, to).await?;
        check()?;
        let (manager, source, ticket) = (claude.clone(), id.to_string(), turn.ticket);
        let guard: Guard = Box::new(move || manager.check_switch(&source, ticket));
        let text = format!("{history}\n\n{PROMPT}");
        app.tasks.deliver_fallback(&target, text, id, guard).await?;
        app.tasks.reveal_fallback(&target).await
    }
    .await;
    if handed.is_err() {
        if committing {
            app.tasks.cancel(&target);
            if let Err(error) = app.tasks.reveal_fallback(&target).await {
                tracing::warn!("cannot show the switch's task: {error:#}");
            }
        } else if let Err(error) = app.tasks.discard_fallback(&target).await {
            tracing::warn!("cannot delete the switch's task: {error:#}");
        }
    }
    handed
}

/// The CL tasks as switches from ordinary tasks use them.
pub struct Targets(pub gp::AppSlot);

impl Targets {
    fn app(&self) -> anyhow::Result<Arc<App>> {
        self.0
            .get()
            .and_then(Weak::upgrade)
            .context("アプリを終了しています")
    }
}

/// The rule of the old app's model-choice.js: the aliases stay usable whatever the picker
/// shows; other models must be shown in it.
fn check_model(app: &App, model: &str) -> anyhow::Result<()> {
    if ALIASES.contains(&model) {
        return Ok(());
    }
    let settings = app.backend.settings.get();
    let snapshot = app
        .backend
        .catalog
        .snapshot(&settings, &Accounts::default());
    let shown = snapshot.find("anthropic", model).is_some_and(|info| {
        let value = format!("claude:{model}");
        *settings
            .model_visibility
            .get(&value)
            .unwrap_or(&info.listed)
    });
    if !shown {
        bail!("モデルを選び直してください");
    }
    Ok(())
}

/// Claude Code runs a task the user did not start with it: they must have agreed to how it
/// is paid, as for every run without them (auth.rs).
pub async fn check_consent(app: &App, workspace: &str) -> anyhow::Result<()> {
    match app.claude_auth.problem(Path::new(workspace)).await {
        Some(problem) => bail!(problem),
        None => Ok(()),
    }
}

impl ClaudeTargets for Targets {
    fn create(&self, new: ClaudeTarget) -> BoxFuture<'_, anyhow::Result<String>> {
        Box::pin(async move {
            let app = self.app()?;
            check_model(&app, &new.model)?;
            check_consent(&app, &new.workspace).await?;
            let task = app.claude.create(NewTask {
                workspace: new.workspace,
                model: Some(Some(new.model)),
                effort: Some(new.effort),
                switch: Some(SwitchTarget {
                    title: new.title,
                    from: new.from,
                }),
                ..NewTask::default()
            })?;
            if let Err(error) = app.claude.flush_checked().await {
                app.claude.discard_for_switch(&task.id);
                return Err(error.context("切り替えを保存できませんでした"));
            }
            Ok(task.id)
        })
    }

    fn deliver<'a>(
        &'a self,
        id: &'a str,
        prompt: String,
        guard: Guard,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move { self.app()?.claude.send_for_switch(id, prompt, guard).await })
    }

    fn reveal<'a>(&'a self, id: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move { self.app()?.claude.reveal(id).await })
    }

    fn discard(&self, id: &str) {
        if let Ok(app) = self.app() {
            app.claude.discard_for_switch(id);
        }
    }

    fn stop(&self, id: &str) {
        if let Ok(app) = self.app()
            && let Err(error) = app.claude.stop_for_switch(id)
        {
            tracing::warn!("cannot stop the switch's Claude Code: {error:#}");
        }
    }
}
