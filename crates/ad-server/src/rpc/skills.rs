//! The skills of a workspace, for the composer's `/` list and 設定 → スキル, and the
//! improvement of a skill or a project's AGENTS.md (skills/improve).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Ctx, Reply, Router, parse};
use crate::skills::translate::Engine;
use crate::skills::{self, Skill, improve};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Place {
    thread_id: Option<String>,
    workspace: Option<String>,
    /// For `skills.delete`: the row the user confirmed.
    file: Option<String>,
    target: Option<String>,
    /// For `skills.translate`: the model the user picked.
    engine: Option<String>,
    /// For `skills.translate`: sent only when the user ticked the consent to how Claude
    /// Code pays, which is then saved.
    #[serde(default)]
    auth_confirmation: Value,
}

pub fn register(router: &mut Router) {
    router.add("skills.list", |ctx, params| async move {
        let found = discover(&ctx, &parse::<Place>(params)?).await?;
        Ok(json!({ "skills": skills::list(&found) }))
    });
    router.add("skills.overview", |ctx, params| async move {
        let found = discover(&ctx, &parse::<Place>(params)?).await?;
        let mut rows = skills::overview(&found);
        ctx.app.translator.annotate(&mut rows);
        let improver = ctx.app.improver.clone();
        let changed = tokio::task::spawn_blocking(move || {
            found
                .iter()
                .map(|skill| {
                    improver
                        .snapshots
                        .changed(&improve::skill_key(skill), &skill.target)
                })
                .collect::<Vec<bool>>()
        })
        .await?;
        for (row, changed) in rows.as_array_mut().into_iter().flatten().zip(changed) {
            if changed {
                row["improved"] = true.into();
            }
        }
        Ok(json!({ "skills": rows }))
    });
    // Reads the saved conversations of every kind of task; asks no model.
    router.add("skills.usage", |ctx, params| async move {
        let found = discover(&ctx, &parse::<Place>(params)?).await?;
        let improver = ctx.app.improver.clone();
        let counts = tokio::task::spawn_blocking(move || {
            let known: HashSet<&str> = found.iter().map(|skill| skill.name.as_str()).collect();
            let since = now() - improve::WINDOW_MS;
            anyhow::Ok(improve::counts(&improver.sessions(since)?, &known, since))
        })
        .await??;
        Ok(json!({ "counts": counts }))
    });
    router.add("skills.audit", |ctx, _| async move {
        let target = improve::Audit::Skills(ctx.app.tasks.skill_tool());
        audit(ctx, target).await
    });
    router.add("agentsMd.audit", |ctx, _| async move {
        let target = improve::Audit::Agents(ctx.app.tasks.user_instruction_files());
        audit(ctx, target).await
    });
    // Writes the material and the copy to put back; the window opens the task.
    router.add("skills.improve", |ctx, params| async move {
        let place = parse::<Place>(params)?;
        let found = discover(&ctx, &place).await?;
        let skill = listed(&found, &place, MOVED)?.clone();
        let improver = ctx.app.improver.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            let known: HashSet<&str> = found.iter().map(|skill| skill.name.as_str()).collect();
            improver.skill(&skill, &known, now())
        })
        .await??;
        Ok(json!({ "prompt": prepared.prompt, "count": prepared.count }))
    });
    router.add("skills.restore", |ctx, params| async move {
        let place = parse::<Place>(params)?;
        let found = discover(&ctx, &place).await?;
        let skill = listed(&found, &place, MOVED)?.clone();
        let improver = ctx.app.improver.clone();
        tokio::task::spawn_blocking(move || {
            improver
                .snapshots
                .restore(&improve::skill_key(&skill), &skill.target)
        })
        .await??;
        Ok(json!({ "restored": true }))
    });
    router.add("agentsMd.state", |ctx, params| async move {
        let workspace = project(&parse::<Place>(params)?)?;
        let improver = ctx.app.improver.clone();
        let changed = tokio::task::spawn_blocking(move || {
            let file = improver.agents_target(&workspace);
            improver
                .snapshots
                .changed(&improve::agents_key(&workspace), &file)
        })
        .await?;
        Ok(json!({ "changed": changed }))
    });
    router.add("agentsMd.improve", |ctx, params| async move {
        let workspace = project(&parse::<Place>(params)?)?;
        let improver = ctx.app.improver.clone();
        let prepared =
            tokio::task::spawn_blocking(move || improver.agents(&workspace, now())).await??;
        Ok(json!({ "prompt": prepared.prompt, "count": prepared.count }))
    });
    router.add("agentsMd.restore", |ctx, params| async move {
        let workspace = project(&parse::<Place>(params)?)?;
        let improver = ctx.app.improver.clone();
        tokio::task::spawn_blocking(move || {
            let file = improver.agents_target(&workspace);
            improver
                .snapshots
                .restore(&improve::agents_key(&workspace), &file)
        })
        .await??;
        Ok(json!({ "restored": true }))
    });
    // How Claude Code pays where it translates; asks no model.
    router.add("skills.claudeAuth", |ctx, _| async move {
        let folder = ctx.app.translator.claude_folder()?;
        let folder = folder.to_string_lossy();
        ctx.app.teams.inspect_claude_auth(&folder, None).await
    });
    // Billed model calls, made only for this request (skills/translate.rs).
    router.add("skills.translate", |ctx, params| async move {
        translate(ctx, parse::<Place>(params)?).await
    });
    router.add("skills.delete", |ctx, params| async move {
        delete(ctx, parse::<Place>(params)?).await
    });
}

/// Only registered projects, never a list of paths supplied by the caller.
async fn audit(ctx: Ctx, target: improve::Audit) -> Reply {
    let mut workspaces = ctx.app.backend.settings.get().workspaces.clone();
    if matches!(target, improve::Audit::Skills(_)) {
        workspaces.push(ctx.app.paths.my_pc.to_string_lossy().into_owned());
    }
    let improver = ctx.app.improver.clone();
    let prepared =
        tokio::task::spawn_blocking(move || improver.audit(target, &workspaces, now())).await??;
    Ok(json!({ "prompt": prepared.prompt, "count": prepared.count }))
}

/// The task's folder, or the folder the window named.
async fn discover(ctx: &Ctx, place: &Place) -> anyhow::Result<Vec<Skill>> {
    let workspace = match place.thread_id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => ctx.app.tasks.workspace_of(id),
        None => place.workspace.clone(),
    };
    let workspace = workspace
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("ワークスペースがありません")?;
    ctx.app.tasks.skills(&workspace).await
}

/// The descriptions of the skills the overview lists, so that no other text can be sent.
async fn translate(ctx: Ctx, place: Place) -> Reply {
    let engine = Engine::parse(place.engine.as_deref())?;
    if matches!(engine, Engine::Haiku)
        && let Some(confirmation) = super::teams::confirmation(&place.auth_confirmation)?
    {
        let folder = ctx.app.translator.claude_folder()?;
        ctx.app
            .teams
            .confirm_claude(&folder, &confirmation, None)
            .await?;
    }
    let descriptions = discover(&ctx, &place)
        .await?
        .into_iter()
        .map(|skill| skill.description)
        .collect();
    let app = &ctx.app;
    let run = app
        .translator
        .translate(descriptions, engine, &app.claude_auth, &app.gp.account);
    tokio::select! {
        translated = run => Ok(json!({ "translated": translated? })),
        // Dropping the run ends claude; GP's own shutdown ends Codex.
        () = app.shutdown.cancelled() => bail!("アプリを終了しています"),
    }
}

const MOVED: &str = "対象の場所が変わりました。一覧を確認してください";

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The row the user acted on, found among the listed skills, so that no other path can be
/// named.
fn listed<'a>(found: &'a [Skill], place: &Place, moved: &str) -> anyhow::Result<&'a Skill> {
    let skill = found
        .iter()
        .find(|skill| Some(&*skill.file.to_string_lossy()) == place.file.as_deref())
        .context("この skill は見つかりません")?;
    if Some(&*skill.target.to_string_lossy()) != place.target.as_deref() {
        bail!("{moved}");
    }
    Ok(skill)
}

/// A project's folder, for its AGENTS.md.
fn project(place: &Place) -> anyhow::Result<PathBuf> {
    place
        .workspace
        .as_deref()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_dir())
        .context("プロジェクトのフォルダがありません")
}

/// Only a listed skill can be deleted.
async fn delete(ctx: Ctx, place: Place) -> Reply {
    let found = discover(&ctx, &place).await?;
    let skill = listed(
        &found,
        &place,
        "削除対象が変わりました。一覧を確認してください",
    )?;
    let target = skill.target.clone();
    let shown = target.to_string_lossy().into_owned();
    tokio::task::spawn_blocking(move || remove(&target))
        .await
        .context("a file task stopped")?
        .with_context(|| format!("{shown} を削除できません"))?;
    Ok::<Value, anyhow::Error>(json!({ "deleted": shown }))
}

/// A link is removed itself; what it points to stays.
fn remove(target: &Path) -> std::io::Result<()> {
    let kind = std::fs::symlink_metadata(target)?.file_type();
    if kind.is_symlink() {
        // On Windows a link to a folder is removed as a folder.
        return std::fs::remove_file(target).or_else(|_| std::fs::remove_dir(target));
    }
    if kind.is_dir() {
        std::fs::remove_dir_all(target)
    } else {
        std::fs::remove_file(target)
    }
}
